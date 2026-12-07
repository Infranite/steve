//! Upgrading paired Nodes to the Hub's own release (the Hub decides, the Node executes).
//!
//! A Node can be upgraded when its `probe_build` reports upgrade support and its build: never
//! guessed from a version number. Its owner's policy (`nodes.upgrade_policy`, else the Hub's
//! default, `notify` unless set) says whether the Hub does it on its own (`auto`), only shows it
//! (`notify`) or neither (`off`); the instance owner may always ask from Devices.
//!
//! One upgrade, `node_upgrades` row by row (each phase written before it is taken):
//!
//! 1. `preparing`: the archive for the Node's target — this Hub's own `steve-node` and `steve` when
//!    the Node is the Hub's platform, else the published installer archive checked against the
//!    release's manifest ([`super::install::installer`]) — kept under `<data>/node-upgrades`.
//! 2. `staging` → `staged`: the Node fetches it either over signed HTTP `GET /node/upgrades/{operation}`
//!    (supporting `Range` resume and `ETag`) or over its link (`blob.fetch` under the upgrade's
//!    operation: only that Node, only that file, only while it stages), checks it and unpacks it
//!    beside its release ([`Discovery::upgrade_stage`]). Staging fails only after 10 minutes with no
//!    transfer progress (bytes served by the Hub, HTTP resumes below the high watermark, or Node
//!    received-byte reports) and no `staged` confirmation.
//! 3. `draining`: no new turns go to the Node; the Hub waits for its running ones to end. Past the
//!    drain time the upgrade is given up, unless it was forced (running turns then end with the
//!    Node's restart and are continued as after any restart). The instance owner may also say
//!    "switch now" while it waits ([`Upgrades::switch_now`]): the wait ends at once, forced.
//! 4. `switching`: the Node switches and goes back on its own if the new release does not link in
//!    time ([`Discovery::upgrade_switch`]); the Hub reads where it ended up.
//!
//! A lost answer is asked about ([`Discovery::upgrade_status`]), never sent again. After a Hub
//! restart an unfinished upgrade is settled from the Node's state, never run on.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU64;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::header::{
    ACCEPT_RANGES, AUTHORIZATION, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE,
    COOKIE, ETAG, IF_RANGE, RANGE, RETRY_AFTER,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use steve_node_api::*;
use steve_node_wire::identity;
use steve_runtime::policy::{Limiter as RateLimiter, RateLimit};
use steve_store::Store;
use steve_store::nodes::{self as store_nodes, UPGRADE_DONE, UpgradeCancelTransition, UpgradeRow};
use steve_types::devices::{
    NODE_UPGRADE_AUTO_RETRY_MAX_ATTEMPTS, NODE_UPGRADE_RATE_LIMIT_MAX_BPS,
    NODE_UPGRADE_RATE_LIMIT_MIN_BPS, NODE_UPGRADE_REQUESTER_HUB, NodeUpgradeFailure,
    NodeUpgradeFailureCode, NodeUpgradeStep, NodeUpgradeTransferPath,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use super::transfer::{STAGE_STALL, TransferBoard, format_stall_error, format_unpack_timeout};
use super::{Peer, now};

/// The artifact ids of upgrade archives (`node-upgrade.<operation>`).
pub use steve_node_api::upgrade_bridge::ARTIFACT_PREFIX;

/// The phases in which an upgrade has not yet switched: "switch now" still applies.
const WAITING: &[&str] = &["preparing", "staging", "staged", "draining"];
/// Hard per-Node deadline for `probe_build` RPCs: bounded well below the 30 s WebSocket
/// `dead_after` window so a half-open or hanging link fails fast without stalling fleet sweeps.
pub const BUILD_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Hard per-Node deadline for best-effort abandon `upgrade_switch` and reconciliation
/// `upgrade_status` RPCs over the WS link. Matches [`BUILD_PROBE_TIMEOUT`] so an unresponsive
/// Node cannot stall owner requests or fleet sweeps.
const ABANDON_RPC_TIMEOUT: Duration = BUILD_PROBE_TIMEOUT;
/// How long a cached `probe_build` observation counts as fresh before `GET /api/nodes` marks the
/// cached build info stale.
const BUILD_PROBE_FRESH_MS: i64 = 5 * 60 * 1_000;
/// Read buffer per streamed HTTP chunk of an upgrade archive (constant memory per active download).
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
/// Fallback interval between DB phase re-checks while streaming an upgrade archive over HTTP;
/// normal transitions wake streams immediately via the `TransferBoard` watch channel.
const STREAM_PHASE_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// Monotonic sequence avoiding any temporary artifact filename collision across concurrent upgrades.
static TMP_ARTIFACT_SEQ: AtomicU64 = AtomicU64::new(0);

/// Resolved display attributes for the user who requested the latest Node upgrade.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpgradeRequester {
    pub is_self: bool,
    pub name: Option<String>,
}

/// Typed refusal returned by [`Upgrades::start`] and mapped to closed wire codes on
/// `POST /api/nodes/{id}/upgrade`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpgradeStartError {
    HubDevBuild,
    Offline,
    Unknown,
    Manual,
    Current,
    Busy,
    Internal(String),
}

impl UpgradeStartError {
    /// Closed wire error code for HTTP API responses.
    pub const fn as_code(&self) -> &'static str {
        match self {
            Self::HubDevBuild => "hub_dev_build",
            Self::Offline => "offline",
            Self::Unknown => "unknown",
            Self::Manual => "manual",
            Self::Current => "current",
            Self::Busy => "busy",
            Self::Internal(_) => "internal",
        }
    }
}

impl std::fmt::Display for UpgradeStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Internal(detail) => write!(f, "internal: {detail}"),
            _ => f.write_str(self.as_code()),
        }
    }
}

impl std::error::Error for UpgradeStartError {}

/// Typed upgrade eligibility returned by [`Upgrades::assess`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpgradeAssessment {
    Outdated,
    Current,
    Manual,
    Unknown,
    HubDevBuild,
}

impl UpgradeAssessment {
    /// Whether the Hub can initiate an upgrade from this assessment.
    pub const fn can_upgrade(self) -> bool {
        matches!(self, Self::Outdated)
    }

    /// Closed wire reason code for `GET /api/nodes` upgrade views.
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::Outdated => "outdated",
            Self::Current => "current",
            Self::Manual => "manual",
            Self::Unknown => "unknown",
            Self::HubDevBuild => "hub_dev_build",
        }
    }
}

/// Read buffer size when re-hashing an existing cached upgrade archive inside `spawn_blocking`:
/// 256 KiB amortizes read syscalls across ~100 MB archives, aligns with streaming chunk scale,
/// and keeps per-blocking-task heap allocation small.
const SHA_VERIFY_BUF_BYTES: usize = 256 * 1024;

/// Per-verified `(endpoint, node_id, operation)` GCRA quota enforced only after Ed25519
/// signature verification. Reuses `identity::UPGRADE_HTTP_RATE_LIMIT_PER` (10 s) and
/// `UPGRADE_HTTP_RATE_LIMIT_BURST` (5), which accommodates a Node's 15 s `POST /progress`
/// interval and 2–60 s `GET` reconnect backoff.
///
/// There is intentionally no per-source-IP pre-verification bucket: `/node/` only admits loopback
/// peers (`127.0.0.1` / `::1`) and explicitly configured `STEVE_NODE_PROXY_PEERS`, so a local TLS
/// reverse proxy, tailcat (`127.0.0.1`), and colocated local Node all share the same peer IP. A
/// per-IP bucket would collapse into a single shared quota that any unauthenticated flood could
/// exhaust for every legitimate Node. Instead, unauthenticated requests are rejected in memory
/// against active `staging` operations (`TransferBoard::is_active`, `nup_` + 96 random bits)
/// before body reads, store queries, or signature checks.
const UPGRADE_VERIFIED_QUOTA: RateLimit = RateLimit::Gcra {
    units: std::num::NonZeroU32::MIN,
    per: identity::UPGRADE_HTTP_RATE_LIMIT_PER,
    burst: identity::UPGRADE_HTTP_RATE_LIMIT_BURST,
};

/// Rejection stage on Node upgrade HTTP endpoints recorded under
/// `steve_hub_node_upgrade_http_rate_limited_total{endpoint, stage}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UpgradeRateLimitStage {
    /// Pre-verification in-memory filter for unknown or non-staging operations (`409 Conflict`).
    InactiveOperation,
    /// Post-verification per-`(endpoint, node_id, operation)` GCRA rate limit (`429`).
    VerifiedNode,
}

impl UpgradeRateLimitStage {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::InactiveOperation => "inactive_operation",
            Self::VerifiedNode => "verified_node",
        }
    }
}

/// Post-verification GCRA rate limiter for Node upgrade HTTP endpoints, keyed cleanly by
/// `(UpgradeHttpEndpoint, node_id, operation)` only after Ed25519 signature verification passes.
pub(crate) struct UpgradeHttpLimiter {
    verified: RateLimiter<(UpgradeHttpEndpoint, String, String)>,
}

impl Default for UpgradeHttpLimiter {
    fn default() -> Self {
        Self {
            verified: RateLimiter::new(UPGRADE_VERIFIED_QUOTA),
        }
    }
}

impl UpgradeHttpLimiter {
    pub(crate) fn with_clock(clock: Arc<dyn steve_runtime::Clock>) -> Self {
        Self {
            verified: RateLimiter::with_clock(UPGRADE_VERIFIED_QUOTA, clock),
        }
    }

    pub(crate) fn check_verified(
        &self,
        endpoint: UpgradeHttpEndpoint,
        node_id: &str,
        operation: &str,
    ) -> Result<(), Duration> {
        let key = (endpoint, node_id.to_string(), operation.to_string());
        self.verified.check(&key).map_err(|wait| wait.0)
    }
}

struct UpgradeEndError {
    phase: String,
    message: String,
    failure: NodeUpgradeFailure,
}

/// Result of advancing an unfinished upgrade operation's persisted phase.
#[derive(Debug)]
enum PhaseTransition {
    Transitioned,
    AlreadySettled,
    Store(steve_store::StoreError),
    TaskFailed(tokio::task::JoinError),
}

/// Reason an owner cancel request against a Node upgrade did not transition an operation.
#[derive(Debug)]
pub enum UpgradeCancelError {
    NotUpgrading,
    AlreadySwitching,
    Store(steve_store::StoreError),
    TaskFailed(tokio::task::JoinError),
}

/// Lifecycle trigger for pruning unreferenced content-addressed bundles under `<data>/node-upgrades`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BundleCleanupTrigger {
    Startup,
    UpgradeFinished,
    UpgradeCancelled,
    Sweep,
}

impl BundleCleanupTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::UpgradeFinished => "upgrade_finished",
            Self::UpgradeCancelled => "upgrade_cancelled",
            Self::Sweep => "sweep",
        }
    }
}

/// Closed call-site label for `steve_hub_node_upgrade_abandon_rpc_total{site, outcome}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AbandonSite {
    Cancel,
    DrainTimeout,
    SwitchRefused,
    Settle,
    PhaseWrite,
}

impl AbandonSite {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Cancel => "cancel",
            Self::DrainTimeout => "drain_timeout",
            Self::SwitchRefused => "switch_refused",
            Self::Settle => "settle",
            Self::PhaseWrite => "phase_write",
        }
    }
}

/// Counts of bundles reclaimed and protected during one cleanup pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BundleCleanupReport {
    pub removed_files: u64,
    pub reclaimed_bytes: u64,
    pub kept_files: u64,
    pub errors: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AutoRetryDecision {
    Retry { next_attempt: usize },
    Exhausted,
    NonRetryable,
}

enum WaitStagingOutcome {
    State(Box<NodeUpgradeState>),
    Cancelled,
}

struct BundlePin {
    name: String,
    pins: Arc<Mutex<HashMap<String, usize>>>,
}

impl Drop for BundlePin {
    fn drop(&mut self) {
        let mut pins = self.pins.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = pins.get_mut(&self.name) {
            if *count <= 1 {
                pins.remove(&self.name);
            } else {
                *count -= 1;
            }
        }
    }
}

fn is_content_addressed_bundle(name: &str) -> bool {
    name.strip_suffix(".tar.gz")
        .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn should_auto_retry_build(latest: &UpgradeRow, attempts_for_build: usize) -> AutoRetryDecision {
    if latest.phase != "failed"
        || !latest
            .failure
            .as_ref()
            .is_some_and(NodeUpgradeFailure::is_auto_retryable_transfer_failure)
    {
        return AutoRetryDecision::NonRetryable;
    }
    if attempts_for_build >= NODE_UPGRADE_AUTO_RETRY_MAX_ATTEMPTS {
        AutoRetryDecision::Exhausted
    } else {
        AutoRetryDecision::Retry {
            next_attempt: attempts_for_build + 1,
        }
    }
}

fn duration_ms_u64(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn reported_staging_done(st: &super::transfer::StagingState) -> u64 {
    st.node_received.unwrap_or_else(|| {
        if st.path == Some(NodeUpgradeTransferPath::Http) && st.session_high < st.done {
            st.session_high
        } else {
            st.done
        }
    })
}

fn step_for_hub_phase(phase: &str) -> NodeUpgradeStep {
    match phase {
        "preparing" => NodeUpgradeStep::Preparing,
        "staging" => NodeUpgradeStep::Staging,
        "staged" | "draining" => NodeUpgradeStep::Draining,
        "switching" => NodeUpgradeStep::Switching,
        _ => NodeUpgradeStep::Unknown,
    }
}

async fn wait_for_cancel(cancel_rx: &mut tokio::sync::watch::Receiver<bool>) {
    if *cancel_rx.borrow() {
        return;
    }
    loop {
        match cancel_rx.changed().await {
            Ok(()) if *cancel_rx.borrow() => return,
            Ok(()) => {}
            Err(_) => std::future::pending::<()>().await,
        }
    }
}

/// Any Hub-settled upgrade row may still have a pre-switch `staging`/`staged` record on the Node
/// (including `unknown` rows after a Hub restart or `failed` rows from a phase-write error);
/// whether an abandon RPC is actually sent is decided by the Node's live `upgrade_status`.
fn needs_abandon_reconcile(row: &UpgradeRow) -> bool {
    UPGRADE_DONE.contains(&row.phase.as_str())
}

fn phase_write_error(step: NodeUpgradeStep, message: String) -> Box<UpgradeEndError> {
    let mut failure = NodeUpgradeFailure::new(step, NodeUpgradeFailureCode::Unknown, false);
    failure.detail = Some(message.clone());
    Box::new(UpgradeEndError {
        phase: "failed".to_string(),
        message,
        failure,
    })
}

fn classify_node_failure(
    state_failure: Option<NodeUpgradeFailure>,
    raw_error: Option<&str>,
    phase: &str,
    default_step: NodeUpgradeStep,
    staging: Option<&super::transfer::StagingState>,
) -> (String, NodeUpgradeFailure) {
    let msg = raw_error.unwrap_or_default().to_string();
    let backfill_staging = |failure: &mut NodeUpgradeFailure| {
        if matches!(failure.step, NodeUpgradeStep::Staging)
            && let Some(st) = staging
        {
            failure.path = failure.path.or(st.path);
            failure.done = failure.done.or_else(|| Some(reported_staging_done(st)));
            failure.total = failure.total.or((st.total > 0).then_some(st.total));
        }
    };
    if let Some(mut failure) = state_failure {
        failure.switched = failure.switched || phase == "rolled_back";
        if failure.detail.is_none() && !msg.is_empty() {
            failure.detail = Some(msg.clone());
        }
        backfill_staging(&mut failure);
        return (msg, failure);
    }
    // Frozen v1 Node errors stay opaque plain text everywhere: never parse strings into typed
    // codes. Classify from structured phase/step only and preserve raw text as `detail`.
    let mut failure = if phase == "rolled_back" {
        NodeUpgradeFailure::new(default_step, NodeUpgradeFailureCode::RolledBack, true)
    } else {
        NodeUpgradeFailure::new(default_step, NodeUpgradeFailureCode::NodeFailed, false)
    };
    if !msg.is_empty() {
        failure.detail = Some(msg.clone());
    }
    backfill_staging(&mut failure);
    (msg, failure)
}

/// What the orchestration needs of the fleet, so tests can stand in.
pub trait Fleet: Send + Sync {
    fn discovery(&self, node: &NodeId) -> Arc<dyn Discovery>;
    fn link_snapshot(&self, node: &str) -> super::LinkSnapshot;
    /// Stop (or start again) giving the Node new turns.
    fn hold(&self, node: &str, on: bool);
    /// Shared transfer progress & HTTP stream cancellation board (when backed by [`LiveFleet`]).
    fn upgrade_transfers(&self) -> Option<Arc<TransferBoard>> {
        None
    }
}

/// The real fleet: each Node's link and coordinator.
pub struct LiveFleet {
    pub fleet: Arc<super::NodeFleet>,
}

impl Fleet for LiveFleet {
    fn link_snapshot(&self, node: &str) -> super::LinkSnapshot {
        self.fleet.link_snapshot(node)
    }
    fn discovery(&self, node: &NodeId) -> Arc<dyn Discovery> {
        self.fleet.remote(node)
    }
    fn hold(&self, node: &str, on: bool) {
        if let Some(rt) = self.fleet.runtime_for(node) {
            rt.set_paused(on);
        }
    }
    fn upgrade_transfers(&self) -> Option<Arc<TransferBoard>> {
        Some(self.fleet.upgrade_transfers())
    }
}

#[derive(Debug, Clone)]
pub struct Timing {
    pub poll: Duration,
    /// Maximum silence with no transfer progress or unpack completion before staging fails
    /// ([`STAGE_STALL`]).
    pub stage_stall: Duration,
    /// Waiting for the Node's turns to end (`STEVE_NODE_UPGRADE_DRAIN_SECS`, default 30 min).
    pub drain: Duration,
    /// The new release's time to link before the Node goes back (`STEVE_NODE_UPGRADE_HEALTH_SECS`,
    /// default 180 s).
    pub health: Duration,
    /// Hard per-Node deadline for `probe_build` RPCs ([`BUILD_PROBE_TIMEOUT`]).
    pub probe: Duration,
}

impl Timing {
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Timing {
        let secs = |k: &str, d: u64| {
            var(k)
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|v| *v > 0)
                .unwrap_or(d)
        };
        Timing {
            poll: Duration::from_secs(2),
            stage_stall: STAGE_STALL,
            drain: Duration::from_secs(secs("STEVE_NODE_UPGRADE_DRAIN_SECS", 30 * 60)),
            health: Duration::from_secs(secs("STEVE_NODE_UPGRADE_HEALTH_SECS", 180)),
            probe: BUILD_PROBE_TIMEOUT,
        }
    }
}

/// What a Node told the Hub about itself on a specific link generation.
#[derive(Debug, Clone, PartialEq)]
pub struct Seen {
    pub generation: u64,
    pub build: Option<BuildIdentity>,
    pub upgradable: bool,
    pub at: i64,
}

pub struct Upgrades {
    store: Store,
    data_dir: PathBuf,
    fleet: Arc<dyn Fleet>,
    /// The Hub's own build; `None` (a development build): nothing to upgrade to.
    hub: Option<BuildIdentity>,
    /// The Hub's release directory (`release.json`, `bin/steve-node`), for Nodes of its platform.
    release_dir: Option<PathBuf>,
    timing: Timing,
    probe_timeout_ms: std::sync::atomic::AtomicU64,
    seen: Mutex<HashMap<String, Seen>>,
    /// Nodes whose latest `probe_build` for the recorded link generation failed or timed out;
    /// their last-known [`Seen`] stays visible for display but is marked `stale: true` while that
    /// generation remains current.
    stale: Mutex<HashMap<String, u64>>,
    /// Latest link generation with a background `probe_build` currently in flight per Node
    /// (deduplicates same-generation polls without swallowing a higher-generation reconnect).
    in_flight: Mutex<HashMap<String, u64>>,
    /// Upgrades the owner asked to switch now: their drain stops waiting. Kept in memory only, as
    /// an upgrade cut off by a Hub restart is settled, never run on.
    switch_now: Mutex<HashSet<String>>,
    /// Per-operation watch channels used to wake in-flight orchestration tasks immediately when
    /// the owner cancels an upgrade (`abandoned`).
    cancels: Mutex<HashMap<String, tokio::sync::watch::Sender<bool>>>,
    /// Latest per-Node operation ID confirmed abandoned on the Node (`upgrade_status` terminal /
    /// missing or `upgrade_switch(abandon=true)` succeeded), preventing repeated sweep RPCs.
    reconciled_abandons: Mutex<HashMap<String, String>>,
    /// Active bundle filenames pinned during artifact preparation before `set_upgrade_artifact`
    /// commits to SQLite, preventing concurrent cleanup passes from deleting a newly built archive.
    in_flight_bundles: Arc<Mutex<HashMap<String, usize>>>,
    /// Serializes `<data>/node-upgrades/` cleanup passes so concurrent triggers do not double-unlink.
    cleanup_lock: tokio::sync::Mutex<()>,
    /// In-memory staging progress & active HTTP stream cancellation board.
    transfers: Arc<TransferBoard>,
}

fn hub_build() -> Option<BuildIdentity> {
    Some(BuildIdentity {
        version: option_env!("STEVE_BUILD_VERSION")?.into(),
        commit: option_env!("STEVE_BUILD_COMMIT")?.into(),
        target: env!("STEVE_BUILD_TARGET").into(),
    })
}

/// `<release>/bin/steve-hub` → `<release>`, when it holds a release manifest.
fn own_release_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let dir = exe.parent()?.parent()?.to_path_buf();
    dir.join("release.json").is_file().then_some(dir)
}

impl Upgrades {
    pub fn new(
        store: Store,
        data_dir: PathBuf,
        fleet: Arc<dyn Fleet>,
        timing: Timing,
    ) -> Arc<Self> {
        Self::with(
            store,
            data_dir,
            fleet,
            timing,
            hub_build(),
            own_release_dir(),
        )
    }

    pub fn with(
        store: Store,
        data_dir: PathBuf,
        fleet: Arc<dyn Fleet>,
        timing: Timing,
        hub: Option<BuildIdentity>,
        release_dir: Option<PathBuf>,
    ) -> Arc<Self> {
        let transfers = fleet.upgrade_transfers().unwrap_or_default();
        Arc::new(Upgrades {
            store,
            data_dir,
            fleet,
            hub,
            release_dir,
            probe_timeout_ms: std::sync::atomic::AtomicU64::new(timing.probe.as_millis() as u64),
            timing,
            seen: Mutex::new(HashMap::new()),
            stale: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(HashMap::new()),
            switch_now: Mutex::new(HashSet::new()),
            cancels: Mutex::new(HashMap::new()),
            reconciled_abandons: Mutex::new(HashMap::new()),
            in_flight_bundles: Arc::new(Mutex::new(HashMap::new())),
            cleanup_lock: tokio::sync::Mutex::new(()),
            transfers,
        })
    }

    pub fn transfers(&self) -> Arc<TransferBoard> {
        self.transfers.clone()
    }

    pub fn hub(&self) -> Option<&BuildIdentity> {
        self.hub.as_ref()
    }

    /// Overrides the per-Node `probe_build` deadline (used by deterministic timeout tests).
    pub fn set_probe_timeout(&self, timeout: Duration) {
        let ms = u64::try_from(timeout.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        self.probe_timeout_ms
            .store(ms, std::sync::atomic::Ordering::Relaxed);
    }

    fn probe_timeout(&self) -> Duration {
        Duration::from_millis(
            self.probe_timeout_ms
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    pub fn seen(&self, node: &str) -> Option<Seen> {
        self.seen.lock().unwrap().get(node).cloned()
    }

    pub fn seen_for_generation(&self, node: &str, generation: u64) -> Option<Seen> {
        self.seen(node).filter(|s| s.generation == generation)
    }

    /// Spawns a background `probe_build` for `node` unless one is already in flight for the
    /// current link generation, preventing repeated `GET /api/nodes` polls from stacking
    /// concurrent probes on a hanging link while allowing a reconnect (higher generation) to
    /// probe immediately without being dropped behind an older connection's hanging probe.
    pub fn spawn_look_if_idle(self: &Arc<Self>, store: Store, node: String) {
        let Some(generation) = self.fleet.link_snapshot(&node).generation else {
            return;
        };
        {
            let mut active = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            if active
                .get(&node)
                .is_some_and(|&in_flight_gen| in_flight_gen >= generation)
            {
                return;
            }
            active.insert(node.clone(), generation);
        }
        let up = self.clone();
        tokio::spawn(async move {
            struct Guard<'a> {
                map: &'a Mutex<HashMap<String, u64>>,
                node: String,
                generation: u64,
            }
            impl Drop for Guard<'_> {
                fn drop(&mut self) {
                    let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
                    if map.get(&self.node) == Some(&self.generation) {
                        map.remove(&self.node);
                    }
                }
            }
            let _guard = Guard {
                map: &up.in_flight,
                node: node.clone(),
                generation,
            };
            if up.look_for_generation(&node, generation).await.is_some() {
                super::tell(&store, &node).await;
            }
        });
    }

    /// Asks a linked Node what it runs and caches it under the active link generation.
    /// Returns `None` when the Node is offline, reconnected mid-probe, or failed to answer.
    pub async fn look(&self, node: &str) -> Option<Seen> {
        let generation = self.fleet.link_snapshot(node).generation?;
        self.look_for_generation(node, generation).await
    }

    fn mark_stale(&self, node: &str, generation: u64) {
        let mut stale = self.stale.lock().unwrap_or_else(|e| e.into_inner());
        stale
            .entry(node.into())
            .and_modify(|g| *g = (*g).max(generation))
            .or_insert(generation);
    }

    fn clear_stale(&self, node: &str, generation: u64) {
        let mut stale = self.stale.lock().unwrap_or_else(|e| e.into_inner());
        if stale.get(node).is_some_and(|&g| g <= generation) {
            stale.remove(node);
        }
    }

    async fn look_for_generation(&self, node: &str, expected_gen: u64) -> Option<Seen> {
        let id = NodeId::new(node).ok()?;
        if self.fleet.link_snapshot(node).generation != Some(expected_gen) {
            return None;
        }
        let started = std::time::Instant::now();
        let timeout = self.probe_timeout();
        let res = tokio::time::timeout(timeout, self.fleet.discovery(&id).probe_build()).await;
        let elapsed = started.elapsed();
        if self.fleet.link_snapshot(node).generation != Some(expected_gen) {
            crate::metrics::record_node_probe(
                node,
                crate::metrics::NodeProbeKind::Build,
                crate::metrics::NodeProbeOutcome::StaleGeneration,
                elapsed,
            );
            tracing::debug!(
                node,
                expected_gen,
                "ignoring stale-generation node build probe result"
            );
            return None;
        }
        let probe = match res {
            Ok(Ok(probe)) => probe,
            Ok(Err(e)) => {
                crate::metrics::record_node_probe(
                    node,
                    crate::metrics::NodeProbeKind::Build,
                    crate::metrics::NodeProbeOutcome::Error,
                    elapsed,
                );
                self.mark_stale(node, expected_gen);
                tracing::warn!(node, error = %e, "node build probe failed");
                return None;
            }
            Err(_) => {
                crate::metrics::record_node_probe(
                    node,
                    crate::metrics::NodeProbeKind::Build,
                    crate::metrics::NodeProbeOutcome::Timeout,
                    elapsed,
                );
                self.mark_stale(node, expected_gen);
                tracing::warn!(
                    node,
                    timeout_ms = timeout.as_millis() as u64,
                    "node build probe timed out"
                );
                return None;
            }
        };
        let s = Seen {
            generation: expected_gen,
            upgradable: probe.upgradable,
            build: probe.build.map(Into::into),
            at: now(),
        };
        if self.fleet.link_snapshot(node).generation != Some(expected_gen) {
            crate::metrics::record_node_probe(
                node,
                crate::metrics::NodeProbeKind::Build,
                crate::metrics::NodeProbeOutcome::StaleGeneration,
                elapsed,
            );
            tracing::debug!(
                node,
                expected_gen,
                "ignoring stale-generation node build probe result"
            );
            return None;
        }
        {
            let mut seen_map = self.seen.lock().unwrap();
            if seen_map
                .get(node)
                .is_some_and(|prev| prev.generation > expected_gen)
            {
                drop(seen_map);
                crate::metrics::record_node_probe(
                    node,
                    crate::metrics::NodeProbeKind::Build,
                    crate::metrics::NodeProbeOutcome::StaleGeneration,
                    elapsed,
                );
                tracing::debug!(
                    node,
                    expected_gen,
                    "dropping superseded node build probe result"
                );
                return None;
            }
            seen_map.insert(node.into(), s.clone());
        }
        crate::metrics::record_node_probe(
            node,
            crate::metrics::NodeProbeKind::Build,
            crate::metrics::NodeProbeOutcome::Ok,
            elapsed,
        );
        self.clear_stale(node, expected_gen);
        if let Some(build) = &s.build {
            self.reconcile_observed(node, build).await;
        }
        Some(s)
    }

    /// Corrects a stale settled failure/unknown upgrade record when the Node reports running that
    /// exact target build (version and commit; version-only when the recorded commit is blank).
    async fn reconcile_observed(&self, node: &str, build: &BuildIdentity) {
        let (store, node_id, version, commit, at) = (
            self.store.clone(),
            node.to_string(),
            build.version.clone(),
            build.commit.clone(),
            now(),
        );
        let reconciled = tokio::task::spawn_blocking(move || {
            store.write(|tx| {
                store_nodes::upgrade_reconcile_observed(tx, &node_id, &version, &commit, at)
            })
        })
        .await;
        match reconciled {
            Ok(Ok(Some(prev))) => {
                tracing::info!(
                    node,
                    op = prev.operation_id,
                    previous_phase = prev.phase,
                    version = build.version,
                    commit = build.commit,
                    "reconciled stale node upgrade record from reported build"
                );
            }
            Ok(Ok(None)) => {}
            Ok(Err(e)) => tracing::warn!(node, error = %e, "reconciling node upgrade record"),
            Err(e) => tracing::warn!(node, error = %e, "reconciling node upgrade record"),
        }
    }

    /// Whether the Hub could upgrade `node` now, and why not.
    pub fn assess(&self, seen: Option<&Seen>) -> UpgradeAssessment {
        let Some(hub) = &self.hub else {
            return UpgradeAssessment::HubDevBuild;
        };
        let Some(seen) = seen else {
            return UpgradeAssessment::Unknown;
        };
        if !seen.upgradable {
            return UpgradeAssessment::Manual;
        }
        match &seen.build {
            None => UpgradeAssessment::Unknown,
            Some(b) if upgrade_bridge::refuse_downgrade(&b.version, &hub.version).is_err() => {
                UpgradeAssessment::Manual
            }
            Some(b) if b.version == hub.version && b.commit == hub.commit => {
                UpgradeAssessment::Current
            }
            Some(_) => UpgradeAssessment::Outdated,
        }
    }

    /// Starts upgrading `node` to the Hub's release for `by`; the operation id. Refused with a
    /// typed error when the Node is offline, switched link generations mid-probe, or cannot be
    /// upgraded.
    pub async fn start(
        self: &Arc<Self>,
        node: &str,
        by: &str,
        force: bool,
    ) -> Result<String, UpgradeStartError> {
        let hub = self.hub.clone().ok_or(UpgradeStartError::HubDevBuild)?;
        let Some(expected_gen) = self.fleet.link_snapshot(node).generation else {
            return Err(UpgradeStartError::Offline);
        };
        let seen = self.look_for_generation(node, expected_gen).await;
        if self.fleet.link_snapshot(node).generation != Some(expected_gen) {
            return Err(UpgradeStartError::Offline);
        }
        let Some(seen) = seen else {
            return Err(UpgradeStartError::Unknown);
        };
        if seen.generation != expected_gen {
            return Err(UpgradeStartError::Offline);
        }
        match self.assess(Some(&seen)) {
            UpgradeAssessment::Outdated => {}
            UpgradeAssessment::HubDevBuild => return Err(UpgradeStartError::HubDevBuild),
            UpgradeAssessment::Manual => return Err(UpgradeStartError::Manual),
            UpgradeAssessment::Current => return Err(UpgradeStartError::Current),
            UpgradeAssessment::Unknown => return Err(UpgradeStartError::Unknown),
        }
        let build = seen.build.ok_or(UpgradeStartError::Unknown)?;
        let op = format!(
            "nup_{}",
            hex::encode(
                steve_node_wire::identity::random::<12>()
                    .map_err(|e| UpgradeStartError::Internal(e.to_string()))?,
            )
        );
        let row = UpgradeRow {
            operation_id: op.clone(),
            node_id: node.into(),
            version: hub.version.clone(),
            commit_sha: hub.commit.clone(),
            target: build.target.clone(),
            from_version: Some(build.version.clone()),
            artifact: format!("{ARTIFACT_PREFIX}{op}"),
            file: String::new(),
            sha256: String::new(),
            size: 0,
            requested_by: by.into(),
            force,
            phase: "preparing".into(),
            cancelled_from: None,
            error: None,
            failure: None,
            created: now(),
            updated: now(),
        };
        let store = self.store.clone();
        let inserted = tokio::task::spawn_blocking(move || {
            store.write(|tx| store_nodes::upgrade_insert(tx, &row))
        })
        .await
        .map_err(|e| UpgradeStartError::Internal(e.to_string()))?
        .map_err(|e| UpgradeStartError::Internal(e.to_string()))?;
        if !inserted {
            return Err(UpgradeStartError::Busy);
        }
        let me = self.clone();
        let op2 = op.clone();
        tokio::spawn(async move { me.run(&op2).await });
        Ok(op)
    }

    /// Asks `node`'s unfinished upgrade to stop waiting for its running turns and switch now (they
    /// end with the Node's restart and are continued as after any restart); its operation id.
    /// Never starts another upgrade: refused (`not_upgrading`) when none is under way, or
    /// (`switching`) once it is past waiting.
    pub async fn switch_now(&self, node: &str) -> Result<String, String> {
        let (store, node2) = (self.store.clone(), node.to_string());
        let open = tokio::task::spawn_blocking(move || {
            store.write(|tx| {
                let Some(row) = store_nodes::upgrade_latest(tx, &node2)? else {
                    return Ok(Err("not_upgrading"));
                };
                if UPGRADE_DONE.contains(&row.phase.as_str()) {
                    return Ok(Err("not_upgrading"));
                }
                if !WAITING.contains(&row.phase.as_str()) {
                    return Ok(Err("switching"));
                }
                // the record says it was forced
                store_nodes::upgrade_force(tx, &row.operation_id)?;
                Ok(Ok(row.operation_id))
            })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e: steve_store::StoreError| e.to_string())?;
        let op = open.map_err(String::from)?;
        self.switch_now.lock().unwrap().insert(op.clone());
        Ok(op)
    }

    fn register_cancel(&self, op: &str) -> tokio::sync::watch::Receiver<bool> {
        let mut map = self.cancels.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = map.get(op) {
            return tx.subscribe();
        }
        let (tx, rx) = tokio::sync::watch::channel(false);
        map.insert(op.to_string(), tx);
        rx
    }

    async fn send_abandon_best_effort(
        &self,
        d: &dyn Discovery,
        operation: &OperationId,
        op: &str,
        node: &str,
        site: AbandonSite,
    ) -> bool {
        let res = tokio::time::timeout(
            ABANDON_RPC_TIMEOUT,
            d.upgrade_switch(UpgradeSwitch {
                operation: operation.clone(),
                abandon: true,
                force: false,
            }),
        )
        .await;
        let (outcome, cleared) = match &res {
            Ok(Ok(_)) => ("ok", true),
            Ok(Err(e)) => {
                tracing::warn!(node, op, site = site.as_str(), error = %e, "node upgrade abandon RPC failed");
                ("error", false)
            }
            Err(_) => {
                tracing::warn!(
                    node,
                    op,
                    site = site.as_str(),
                    timeout_ms = ABANDON_RPC_TIMEOUT.as_millis() as u64,
                    "node upgrade abandon RPC timed out"
                );
                ("timeout", false)
            }
        };
        if cleared {
            self.reconciled_abandons
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(node.to_string(), op.to_string());
        }
        metrics::counter!(
            "steve_hub_node_upgrade_abandon_rpc_total",
            "site" => site.as_str(),
            "outcome" => outcome,
        )
        .increment(1);
        cleared
    }

    async fn reconcile_abandon(&self, node: &str) {
        let (store, node_id) = (self.store.clone(), node.to_string());
        let latest = match tokio::task::spawn_blocking(move || {
            store.read(|c| store_nodes::upgrade_latest(c, &node_id))
        })
        .await
        {
            Ok(Ok(Some(row))) => row,
            Ok(Ok(None)) => return,
            Ok(Err(e)) => {
                tracing::warn!(node, error = %e, "reconcile node upgrade store read failed");
                metrics::counter!(
                    "steve_hub_node_upgrade_abandon_reconcile_total",
                    "outcome" => "store_error",
                )
                .increment(1);
                return;
            }
            Err(e) => {
                tracing::warn!(node, error = %e, "reconcile node upgrade store read task failed");
                metrics::counter!(
                    "steve_hub_node_upgrade_abandon_reconcile_total",
                    "outcome" => "store_error",
                )
                .increment(1);
                return;
            }
        };
        if !needs_abandon_reconcile(&latest) {
            return;
        }
        {
            let reconciled = self
                .reconciled_abandons
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if reconciled.get(node) == Some(&latest.operation_id) {
                return;
            }
        }
        let (Ok(node_id), Ok(operation)) =
            (NodeId::new(node), OperationId::new(&latest.operation_id))
        else {
            return;
        };
        let d = self.fleet.discovery(&node_id);
        let outcome =
            match tokio::time::timeout(ABANDON_RPC_TIMEOUT, d.upgrade_status(operation.clone()))
                .await
            {
                Ok(Ok(st)) if matches!(st.phase.as_str(), "staging" | "staged") => {
                    match tokio::time::timeout(
                        ABANDON_RPC_TIMEOUT,
                        d.upgrade_switch(UpgradeSwitch {
                            operation,
                            abandon: true,
                            force: false,
                        }),
                    )
                    .await
                    {
                        Ok(Ok(_)) => {
                            self.reconciled_abandons
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(node.to_string(), latest.operation_id.clone());
                            "abandoned"
                        }
                        Ok(Err(e)) => {
                            tracing::warn!(
                                node,
                                op = %latest.operation_id,
                                error = %e,
                                "reconcile node upgrade abandon RPC failed"
                            );
                            "abandon_error"
                        }
                        Err(_) => {
                            tracing::warn!(
                                node,
                                op = %latest.operation_id,
                                timeout_ms = ABANDON_RPC_TIMEOUT.as_millis() as u64,
                                "reconcile node upgrade abandon RPC timed out"
                            );
                            "abandon_timeout"
                        }
                    }
                }
                Ok(Ok(_)) => {
                    self.reconciled_abandons
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(node.to_string(), latest.operation_id.clone());
                    "already_clear"
                }
                Ok(Err(e)) if e.code == Code::Invalid => {
                    self.reconciled_abandons
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(node.to_string(), latest.operation_id.clone());
                    "already_clear"
                }
                Ok(Err(e)) => {
                    tracing::warn!(
                        node,
                        op = %latest.operation_id,
                        error = %e,
                        "reconcile node upgrade status RPC failed"
                    );
                    "status_error"
                }
                Err(_) => {
                    tracing::warn!(
                        node,
                        op = %latest.operation_id,
                        timeout_ms = ABANDON_RPC_TIMEOUT.as_millis() as u64,
                        "reconcile node upgrade status RPC timed out"
                    );
                    "status_timeout"
                }
            };
        metrics::counter!(
            "steve_hub_node_upgrade_abandon_reconcile_total",
            "outcome" => outcome,
        )
        .increment(1);
    }

    /// Cancels `node`'s pre-switch upgrade (`preparing`, `staging`, `staged`, or `draining`):
    /// marks the operation `abandoned` in SQLite, stops any active HTTP download response and link
    /// `read_chunk`, wakes any active orchestration task, and instructs the Node to abandon its
    /// staged state while preserving `.partial-<sha256>` for a later retry.
    pub async fn cancel(
        &self,
        node: &str,
        actor: Option<&str>,
    ) -> Result<String, UpgradeCancelError> {
        let (store, node_id, actor_owned) = (
            self.store.clone(),
            node.to_string(),
            actor.map(str::to_string),
        );
        let transition = tokio::task::spawn_blocking(move || {
            store.write(|tx| {
                let tr = store_nodes::upgrade_cancel(tx, &node_id, now())?;
                if let UpgradeCancelTransition::Cancelled { operation_id, .. } = &tr
                    && let Some(who) = actor_owned.as_deref()
                {
                    store_nodes::audit(
                        tx,
                        Some(&node_id),
                        Some(who),
                        "upgrade_cancel",
                        Some(operation_id),
                        now(),
                    )?;
                }
                Ok::<_, steve_store::StoreError>(tr)
            })
        })
        .await
        .map_err(UpgradeCancelError::TaskFailed)?
        .map_err(UpgradeCancelError::Store)?;

        let (op, previous_phase) = match transition {
            UpgradeCancelTransition::Cancelled {
                operation_id,
                previous_phase,
            } => (operation_id, previous_phase),
            UpgradeCancelTransition::NotUpgrading => {
                return Err(UpgradeCancelError::NotUpgrading);
            }
            UpgradeCancelTransition::AlreadySwitching => {
                return Err(UpgradeCancelError::AlreadySwitching);
            }
        };

        self.transfers.finish_staging(&op);
        self.switch_now
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&op);
        {
            let mut cancels = self.cancels.lock().unwrap_or_else(|e| e.into_inner());
            match cancels.get(&op) {
                Some(tx) => {
                    let _ = tx.send(true);
                }
                None => {
                    let (tx, _) = tokio::sync::watch::channel(true);
                    cancels.insert(op.clone(), tx);
                }
            }
        }
        if matches!(previous_phase.as_str(), "staging" | "staged" | "draining")
            && let (Ok(node_id), Ok(operation)) = (NodeId::new(node), OperationId::new(&op))
        {
            let d = self.fleet.discovery(&node_id);
            self.send_abandon_best_effort(&*d, &operation, &op, node, AbandonSite::Cancel)
                .await;
        }
        self.cleanup_unused_bundles(BundleCleanupTrigger::UpgradeCancelled)
            .await;
        Ok(op)
    }

    fn switching_now(&self, op: &str) -> bool {
        self.switch_now.lock().unwrap().contains(op)
    }

    async fn row(&self, op: &str) -> Option<UpgradeRow> {
        let (store, op) = (self.store.clone(), op.to_string());
        tokio::task::spawn_blocking(move || store.read(|c| store_nodes::upgrade_get(c, &op)))
            .await
            .ok()?
            .ok()?
    }

    async fn phase(
        &self,
        op: &str,
        phase: &str,
        error: Option<String>,
        failure: Option<&NodeUpgradeFailure>,
    ) -> PhaseTransition {
        let (store, op2, phase2, failure2) = (
            self.store.clone(),
            op.to_string(),
            phase.to_string(),
            failure.cloned(),
        );
        let r = tokio::task::spawn_blocking(move || {
            store.write(|tx| {
                store_nodes::upgrade_phase(
                    tx,
                    &op2,
                    &phase2,
                    error.as_deref(),
                    failure2.as_ref(),
                    now(),
                )
            })
        })
        .await;
        let transition = match r {
            Ok(Ok(true)) => PhaseTransition::Transitioned,
            Ok(Ok(false)) => PhaseTransition::AlreadySettled,
            Ok(Err(e)) => {
                tracing::error!("node upgrade {op}: writing {phase}: {e}");
                PhaseTransition::Store(e)
            }
            Err(e) => {
                tracing::error!("node upgrade {op}: writing {phase} task failed: {e}");
                PhaseTransition::TaskFailed(e)
            }
        };
        // Finish in-memory staging tracking after the DB row leaves `staging` so a concurrent HTTP
        // request cannot see `staging` in SQLite after `finish_staging` removed its entry.
        // Deliberately runs even if the DB write above failed so active streams and staging state
        // do not linger once the Hub decided this upgrade left `staging`.
        if phase != "staging" {
            self.transfers.finish_staging(op);
        }
        transition
    }

    async fn running(&self, node: &str) -> i64 {
        if self.fleet.link_snapshot(node).upgrade_only() {
            let Ok(id) = NodeId::new(node) else {
                return i64::MAX;
            };
            // Ordinary events/snapshots cannot cross this link. A failed observation must not
            // turn into an empty Node and accidentally skip draining.
            let started = std::time::Instant::now();
            return match tokio::time::timeout(
                self.probe_timeout(),
                self.fleet.discovery(&id).probe_build(),
            )
            .await
            {
                Ok(Ok(p)) => {
                    crate::metrics::record_node_probe(
                        node,
                        crate::metrics::NodeProbeKind::Build,
                        crate::metrics::NodeProbeOutcome::Ok,
                        started.elapsed(),
                    );
                    i64::try_from(p.running).unwrap_or(i64::MAX)
                }
                Ok(Err(_)) => {
                    crate::metrics::record_node_probe(
                        node,
                        crate::metrics::NodeProbeKind::Build,
                        crate::metrics::NodeProbeOutcome::Error,
                        started.elapsed(),
                    );
                    i64::MAX
                }
                Err(_) => {
                    crate::metrics::record_node_probe(
                        node,
                        crate::metrics::NodeProbeKind::Build,
                        crate::metrics::NodeProbeOutcome::Timeout,
                        started.elapsed(),
                    );
                    i64::MAX
                }
            };
        }
        let (store, node) = (self.store.clone(), node.to_string());
        tokio::task::spawn_blocking(move || {
            store.read(|c| steve_store::runtime::session_room(c, &node))
        })
        .await
        .ok()
        .and_then(Result::ok)
        .map_or(0, |r| r.running)
    }

    async fn run(self: Arc<Self>, op: &str) {
        let Some(row) = self.row(op).await else {
            return;
        };
        if UPGRADE_DONE.contains(&row.phase.as_str()) {
            self.cancels
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(op);
            return;
        }
        let mut cancel_rx = self.register_cancel(op);
        let node = row.node_id.clone();
        let target_version = row.version.clone();
        let target_commit = row.commit_sha.clone();
        let mut held = false;
        let end = self.drive(&row, &mut held, &mut cancel_rx).await;
        if held {
            self.fleet.hold(&node, false);
        }
        let (phase, plain_error, failure) = match end {
            Ok(phase) => (phase, None, None),
            Err(e) => (e.phase, Some(e.message), Some(e.failure)),
        };
        tracing::info!(
            node,
            op,
            phase,
            error = plain_error.as_deref().unwrap_or(""),
            "node upgrade"
        );
        self.finish(
            op,
            &node,
            &target_version,
            &target_commit,
            &phase,
            plain_error,
            failure.as_ref(),
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish(
        &self,
        op: &str,
        node: &str,
        version: &str,
        commit_sha: &str,
        phase: &str,
        error: Option<String>,
        failure: Option<&NodeUpgradeFailure>,
    ) {
        // Once the switch succeeds, the pre-upgrade observation is obsolete even if the
        // follow-up probe cannot reach the Node. Publish the terminal phase after refreshing.
        if phase == "succeeded" {
            self.seen.lock().unwrap().remove(node);
        }
        self.look(node).await;
        self.switch_now.lock().unwrap().remove(op);
        self.cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(op);
        let transitioned = matches!(
            self.phase(op, phase, error, failure).await,
            PhaseTransition::Transitioned
        );
        if transitioned
            && phase == "failed"
            && failure.is_some_and(NodeUpgradeFailure::is_auto_retryable_transfer_failure)
        {
            let (store, node_id, ver, commit) = (
                self.store.clone(),
                node.to_string(),
                version.to_string(),
                commit_sha.to_string(),
            );
            if let Ok(Ok(Some((policy, attempts)))) = tokio::task::spawn_blocking(move || {
                store.read(|c| {
                    let Some(node) = store_nodes::get(c, &node_id)? else {
                        return Ok::<_, steve_store::StoreError>(None);
                    };
                    let default = store_nodes::upgrade_default(c)?;
                    let policy = node.upgrade_policy.unwrap_or(default);
                    let attempts =
                        store_nodes::upgrade_attempts_for_build(c, &node_id, &ver, &commit)?;
                    Ok(Some((policy, attempts)))
                })
            })
            .await
                && policy == "auto"
                && attempts >= NODE_UPGRADE_AUTO_RETRY_MAX_ATTEMPTS
            {
                metrics::counter!(
                    "steve_hub_node_upgrade_auto_retries_total",
                    "outcome" => "exhausted",
                )
                .increment(1);
            }
        }
        self.cleanup_unused_bundles(BundleCleanupTrigger::UpgradeFinished)
            .await;
    }

    /// The upgrade's steps; how it ended.
    async fn drive(
        &self,
        row: &UpgradeRow,
        held: &mut bool,
        cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<String, Box<UpgradeEndError>> {
        let prepare_failed = |message: String| {
            let mut failure = NodeUpgradeFailure::new(
                NodeUpgradeStep::Preparing,
                NodeUpgradeFailureCode::PrepareFailed,
                false,
            );
            failure.detail = (!message.is_empty()).then_some(message.clone());
            Box::new(UpgradeEndError {
                phase: "failed".to_string(),
                message,
                failure,
            })
        };
        let stage_refused = |message: String, detail: Option<String>| {
            let mut failure = NodeUpgradeFailure::new(
                NodeUpgradeStep::Staging,
                NodeUpgradeFailureCode::StageRefused,
                false,
            );
            failure.detail = detail.or_else(|| (!message.is_empty()).then_some(message.clone()));
            Box::new(UpgradeEndError {
                phase: "failed".to_string(),
                message,
                failure,
            })
        };
        let op = row.operation_id.as_str();
        let node = NodeId::new(row.node_id.clone()).map_err(|e| prepare_failed(e.to_string()))?;
        let operation = OperationId::new(op).map_err(|e| prepare_failed(e.to_string()))?;
        if *cancel_rx.borrow() {
            return Ok("abandoned".into());
        }
        let build = BuildIdentity {
            version: row.version.clone(),
            commit: row.commit_sha.clone(),
            target: row.target.clone(),
        };
        let (file, sha256, size, bundle_pin) = self
            .artifact_pinned(op, &build)
            .await
            .map_err(|e| prepare_failed(format!("preparing the release: {e:#}")))?;
        if *cancel_rx.borrow() {
            drop(bundle_pin);
            return Ok("abandoned".into());
        }
        {
            let (store, op2, file2, sha2) = (
                self.store.clone(),
                op.to_string(),
                file.to_string_lossy().into_owned(),
                sha256.clone(),
            );
            tokio::task::spawn_blocking(move || {
                store.write(|w| {
                    steve_store::node_directory::set_upgrade_artifact(
                        w,
                        &op2,
                        &file2,
                        &sha2,
                        size as i64,
                    )
                })
            })
            .await
            .map_err(|e| prepare_failed(e.to_string()))?
            .map_err(|e| prepare_failed(e.to_string()))?;
        }
        drop(bundle_pin);
        self.transfers.begin(op, size);
        match self.phase(op, "staging", None, None).await {
            PhaseTransition::Transitioned => {
                if *cancel_rx.borrow() {
                    self.transfers.finish_staging(op);
                    return Ok("abandoned".into());
                }
            }
            PhaseTransition::AlreadySettled => {
                self.transfers.finish_staging(op);
                return Ok("abandoned".into());
            }
            PhaseTransition::Store(e) => {
                self.transfers.finish_staging(op);
                return Err(prepare_failed(format!("recording staging phase: {e}")));
            }
            PhaseTransition::TaskFailed(e) => {
                self.transfers.finish_staging(op);
                return Err(prepare_failed(format!("recording staging phase: {e}")));
            }
        }
        let d = self.fleet.discovery(&node);
        let ask = NodeUpgrade {
            operation: operation.clone(),
            build: build.clone(),
            artifact: ArtifactId::new(row.artifact.clone())
                .map_err(|e| stage_refused(e.to_string(), None))?,
            size,
            sha256,
            health_secs: self.timing.health.as_secs() as u32,
        };
        if *cancel_rx.borrow() {
            self.transfers.finish_staging(op);
            return Ok("abandoned".into());
        }
        let stage_res = tokio::select! {
            biased;
            _ = wait_for_cancel(cancel_rx) => {
                self.send_abandon_best_effort(&*d, &operation, op, &row.node_id, AbandonSite::Cancel).await;
                return Ok("abandoned".into());
            }
            res = d.upgrade_stage(ask) => res,
        };
        match stage_res {
            Ok(_) => {}
            // it may have taken it: ask below
            Err(e) if matches!(e.code, Code::OutcomeUnknown | Code::Unavailable) => {}
            Err(e) => {
                if *cancel_rx.borrow() {
                    return Ok("abandoned".into());
                }
                let msg = format!("the node refused: {}", e.safe_detail);
                let detail = (!e.safe_detail.is_empty()).then_some(e.safe_detail);
                return Err(stage_refused(msg, detail));
            }
        }
        if *cancel_rx.borrow() {
            self.send_abandon_best_effort(&*d, &operation, op, &row.node_id, AbandonSite::Cancel)
                .await;
            return Ok("abandoned".into());
        }
        let s = match self
            .wait_staging(&*d, &operation, size, cancel_rx)
            .await
            .map_err(|b| {
                let (message, failure) = *b;
                Box::new(UpgradeEndError {
                    phase: "failed".to_string(),
                    message,
                    failure,
                })
            })? {
            WaitStagingOutcome::Cancelled => return Ok("abandoned".into()),
            WaitStagingOutcome::State(s) => *s,
        };
        if s.phase != "staged" {
            if s.phase == "abandoned" || *cancel_rx.borrow() {
                return Ok("abandoned".into());
            }
            let staging = self.transfers.staging_state(op);
            let (message, failure) = classify_node_failure(
                s.failure,
                s.error.as_deref(),
                &s.phase,
                NodeUpgradeStep::Staging,
                staging.as_ref(),
            );
            return Err(Box::new(UpgradeEndError {
                phase: s.phase,
                message,
                failure,
            }));
        }
        match self.phase(op, "draining", None, None).await {
            PhaseTransition::Transitioned => {
                if *cancel_rx.borrow() {
                    self.send_abandon_best_effort(
                        &*d,
                        &operation,
                        op,
                        &row.node_id,
                        AbandonSite::Cancel,
                    )
                    .await;
                    return Ok("abandoned".into());
                }
            }
            PhaseTransition::AlreadySettled => {
                self.send_abandon_best_effort(
                    &*d,
                    &operation,
                    op,
                    &row.node_id,
                    AbandonSite::Cancel,
                )
                .await;
                return Ok("abandoned".into());
            }
            PhaseTransition::Store(e) => {
                self.send_abandon_best_effort(
                    &*d,
                    &operation,
                    op,
                    &row.node_id,
                    AbandonSite::PhaseWrite,
                )
                .await;
                return Err(phase_write_error(
                    NodeUpgradeStep::Draining,
                    format!("recording draining phase: {e}"),
                ));
            }
            PhaseTransition::TaskFailed(e) => {
                self.send_abandon_best_effort(
                    &*d,
                    &operation,
                    op,
                    &row.node_id,
                    AbandonSite::PhaseWrite,
                )
                .await;
                return Err(phase_write_error(
                    NodeUpgradeStep::Draining,
                    format!("recording draining phase: {e}"),
                ));
            }
        }
        self.fleet.hold(&row.node_id, true);
        *held = true;
        let until = tokio::time::Instant::now() + self.timing.drain;
        let mut force = false;
        loop {
            if *cancel_rx.borrow() {
                return Ok("abandoned".into());
            }
            let running = self.running(&row.node_id).await;
            if *cancel_rx.borrow() {
                return Ok("abandoned".into());
            }
            if running == 0 {
                break;
            }
            if self.switching_now(op) {
                force = true;
                break;
            }
            if tokio::time::Instant::now() >= until {
                if row.force {
                    force = true;
                    break;
                }
                self.send_abandon_best_effort(
                    &*d,
                    &operation,
                    op,
                    &row.node_id,
                    AbandonSite::DrainTimeout,
                )
                .await;
                let msg = format!(
                    "{running} turns still ran after {} s; nothing was switched",
                    self.timing.drain.as_secs()
                );
                let mut failure = NodeUpgradeFailure::new(
                    NodeUpgradeStep::Draining,
                    NodeUpgradeFailureCode::DrainTimeout,
                    false,
                );
                failure.running_turns = Some(running);
                failure.duration_ms = Some(duration_ms_u64(self.timing.drain));
                return Err(Box::new(UpgradeEndError {
                    phase: "failed".to_string(),
                    message: msg,
                    failure,
                }));
            }
            tokio::select! {
                biased;
                _ = wait_for_cancel(cancel_rx) => {
                    return Ok("abandoned".into());
                }
                _ = tokio::time::sleep(self.timing.poll) => {}
            }
        }
        match self.phase(op, "switching", None, None).await {
            // Winning the CAS to `switching` prevents `upgrade_cancel` from settling the row
            // or broadcasting `true` on `cancels`.
            PhaseTransition::Transitioned => {}
            PhaseTransition::AlreadySettled => {
                self.send_abandon_best_effort(
                    &*d,
                    &operation,
                    op,
                    &row.node_id,
                    AbandonSite::Cancel,
                )
                .await;
                return Ok("abandoned".into());
            }
            PhaseTransition::Store(e) => {
                self.send_abandon_best_effort(
                    &*d,
                    &operation,
                    op,
                    &row.node_id,
                    AbandonSite::PhaseWrite,
                )
                .await;
                return Err(phase_write_error(
                    NodeUpgradeStep::Switching,
                    format!("recording switching phase: {e}"),
                ));
            }
            PhaseTransition::TaskFailed(e) => {
                self.send_abandon_best_effort(
                    &*d,
                    &operation,
                    op,
                    &row.node_id,
                    AbandonSite::PhaseWrite,
                )
                .await;
                return Err(phase_write_error(
                    NodeUpgradeStep::Switching,
                    format!("recording switching phase: {e}"),
                ));
            }
        }
        // the Node may still finish something the Hub counted as done: a little patience
        loop {
            match d
                .upgrade_switch(UpgradeSwitch {
                    operation: operation.clone(),
                    abandon: false,
                    force,
                })
                .await
            {
                Ok(_) => break,
                Err(e) if e.code == Code::Busy && tokio::time::Instant::now() < until => {
                    tokio::time::sleep(self.timing.poll).await;
                }
                Err(e) if matches!(e.code, Code::OutcomeUnknown | Code::Unavailable) => {
                    break;
                }
                Err(e) => {
                    self.send_abandon_best_effort(
                        &*d,
                        &operation,
                        op,
                        &row.node_id,
                        AbandonSite::SwitchRefused,
                    )
                    .await;
                    let msg = format!("the node refused to switch: {}", e.safe_detail);
                    let mut failure = NodeUpgradeFailure::new(
                        NodeUpgradeStep::Switching,
                        NodeUpgradeFailureCode::SwitchRefused,
                        false,
                    );
                    failure.detail = (!e.safe_detail.is_empty()).then_some(e.safe_detail);
                    return Err(Box::new(UpgradeEndError {
                        phase: "failed".to_string(),
                        message: msg,
                        failure,
                    }));
                }
            }
        }
        let wait = self.timing.health + Duration::from_secs(5 * 60);
        match self
            .wait(&*d, &operation, wait, |p| {
                UPGRADE_DONE.contains(&p) || p == "abandoned"
            })
            .await
        {
            Some(s) if s.phase == "succeeded" => Ok("succeeded".into()),
            Some(s) => {
                let (message, failure) = classify_node_failure(
                    s.failure,
                    s.error.as_deref(),
                    &s.phase,
                    NodeUpgradeStep::Switching,
                    None,
                );
                Err(Box::new(UpgradeEndError {
                    phase: s.phase,
                    message,
                    failure,
                }))
            }
            None => Err(Box::new(UpgradeEndError {
                phase: "unknown".into(),
                message: "the node did not say how the switch ended".into(),
                failure: NodeUpgradeFailure::new(
                    NodeUpgradeStep::Switching,
                    NodeUpgradeFailureCode::SwitchUnknown,
                    false,
                ),
            })),
        }
    }

    /// Waits for `staging` to finish using one inactivity rule: fails if [`Timing::stage_stall`]
    /// elapses with no progress (bytes served, HTTP resumes, or Node received-byte reports) and no
    /// `staged` completion.
    async fn wait_staging(
        &self,
        d: &dyn Discovery,
        op: &OperationId,
        size: u64,
        cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<WaitStagingOutcome, Box<(String, NodeUpgradeFailure)>> {
        let fallback_start = tokio::time::Instant::now();
        loop {
            if *cancel_rx.borrow() {
                return Ok(WaitStagingOutcome::Cancelled);
            }
            let status_res = tokio::select! {
                biased;
                _ = wait_for_cancel(cancel_rx) => {
                    return Ok(WaitStagingOutcome::Cancelled);
                }
                res = d.upgrade_status(op.clone()) => res,
            };
            if let Ok(s) = status_res
                && s.phase != "staging"
            {
                return Ok(WaitStagingOutcome::State(Box::new(s)));
            }
            let (done, session_high, node_received, total, path, last_activity, completed_at) =
                match self.transfers.staging_state(op.as_str()) {
                    Some(st) => (
                        st.done,
                        st.session_high,
                        st.node_received,
                        if st.total > 0 { st.total } else { size },
                        st.path,
                        st.last_byte_instant.unwrap_or(st.started_at),
                        st.completed_at,
                    ),
                    None => (
                        0,
                        0,
                        None,
                        size,
                        None,
                        fallback_start,
                        (size == 0).then_some(fallback_start),
                    ),
                };
            if last_activity.elapsed() >= self.timing.stage_stall {
                let path_label = path.map_or("none", NodeUpgradeTransferPath::metric_label);
                let waiting_unpack = node_received.map_or(completed_at.is_some(), |r| r >= total);
                if waiting_unpack {
                    metrics::counter!(
                        "steve_hub_node_upgrade_stage_failures_total",
                        "reason" => "unpack_timeout",
                        "path" => path_label,
                    )
                    .increment(1);
                    let mut failure = NodeUpgradeFailure::new(
                        NodeUpgradeStep::Staging,
                        NodeUpgradeFailureCode::UnpackTimeout,
                        false,
                    );
                    failure.path = path;
                    failure.done = Some(total);
                    failure.total = Some(total);
                    failure.duration_ms = Some(duration_ms_u64(self.timing.stage_stall));
                    return Err(Box::new((
                        format_unpack_timeout(total, total, path, self.timing.stage_stall),
                        failure,
                    )));
                }
                let reported_done = node_received.unwrap_or_else(|| {
                    if path == Some(NodeUpgradeTransferPath::Http) && session_high < done {
                        session_high
                    } else {
                        done
                    }
                });
                metrics::counter!(
                    "steve_hub_node_upgrade_stage_failures_total",
                    "reason" => "stall",
                    "path" => path_label,
                )
                .increment(1);
                let mut failure = NodeUpgradeFailure::new(
                    NodeUpgradeStep::Staging,
                    NodeUpgradeFailureCode::StageStall,
                    false,
                );
                failure.path = path;
                failure.done = Some(reported_done);
                failure.total = Some(total);
                failure.duration_ms = Some(duration_ms_u64(self.timing.stage_stall));
                return Err(Box::new((
                    format_stall_error(reported_done, total, path, self.timing.stage_stall),
                    failure,
                )));
            }
            tokio::select! {
                biased;
                _ = wait_for_cancel(cancel_rx) => {
                    return Ok(WaitStagingOutcome::Cancelled);
                }
                _ = tokio::time::sleep(self.timing.poll) => {}
            }
        }
    }

    /// Asks the Node about `op` until `done` says so or `limit` passes (`None`). A Node offline
    /// meanwhile (restarting) is asked again.
    async fn wait(
        &self,
        d: &dyn Discovery,
        op: &OperationId,
        limit: Duration,
        done: impl Fn(&str) -> bool,
    ) -> Option<NodeUpgradeState> {
        let until = tokio::time::Instant::now() + limit;
        loop {
            if let Ok(s) = d.upgrade_status(op.clone()).await
                && done(&s.phase)
            {
                return Some(s);
            }
            if tokio::time::Instant::now() >= until {
                return None;
            }
            tokio::time::sleep(self.timing.poll).await;
        }
    }

    async fn artifact_pinned(
        &self,
        op: &str,
        build: &BuildIdentity,
    ) -> anyhow::Result<(PathBuf, String, u64, BundlePin)> {
        let dir = self.data_dir.join("node-upgrades");
        tokio::fs::create_dir_all(&dir).await?;
        let cache = dir.join("cache");
        let local = self
            .release_dir
            .clone()
            .filter(|_| self.hub.as_ref().is_some_and(|h| h.target == build.target));
        let bytes = upgrade_archive(
            build,
            local,
            super::install::installer(&build.version, &build.commit, &build.target, Some(&cache)),
        )
        .await?;
        let sha = hex::encode(Sha256::digest(&bytes));
        let size = bytes.len() as u64;
        let bundle_name = format!("{sha}.tar.gz");
        let file = dir.join(&bundle_name);
        // Pin this content-addressed filename before probing/writing it so a concurrent
        // `cleanup_unused_bundles` pass never unlinks the file before `set_upgrade_artifact`
        // records it against a live `node_upgrades` row.
        let pin = {
            let mut pins = self
                .in_flight_bundles
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *pins.entry(bundle_name).or_insert(0) += 1;
            BundlePin {
                name: format!("{sha}.tar.gz"),
                pins: Arc::clone(&self.in_flight_bundles),
            }
        };
        if existing_archive_matches_sha(&file, size, &sha).await {
            return Ok((file, sha, size, pin));
        }
        let safe_op: String = op
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let seq = TMP_ARTIFACT_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".{sha}.{safe_op}.{seq}.tmp"));
        let write_and_rename: std::io::Result<()> = async {
            tokio::fs::write(&tmp, &bytes).await?;
            tokio::fs::rename(&tmp, &file).await?;
            Ok(())
        }
        .await;
        if let Err(e) = write_and_rename {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e.into());
        }
        Ok((file, sha, size, pin))
    }

    /// Removes content-addressed `<sha256>.tar.gz` bundles under `<data>/node-upgrades/` that no
    /// live upgrade operation references and no in-flight artifact preparation holds pinned.
    pub async fn cleanup_unused_bundles(
        &self,
        trigger: BundleCleanupTrigger,
    ) -> BundleCleanupReport {
        let _guard = self.cleanup_lock.lock().await;
        let trigger_label = trigger.as_str();
        metrics::counter!(
            "steve_hub_node_upgrade_bundle_cleanup_runs_total",
            "trigger" => trigger_label,
        )
        .increment(1);

        let store = self.store.clone();
        let data_dir = self.data_dir.clone();
        let pins = Arc::clone(&self.in_flight_bundles);
        let report = tokio::task::spawn_blocking(move || {
            let dir = data_dir.join("node-upgrades");
            let entries = match std::fs::read_dir(&dir) {
                Ok(e) => e,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return BundleCleanupReport::default();
                }
                Err(e) => {
                    tracing::warn!(
                        trigger = trigger_label,
                        dir = %dir.display(),
                        error = %e,
                        "node upgrade bundle cleanup failed to read directory"
                    );
                    return BundleCleanupReport {
                        errors: 1,
                        ..BundleCleanupReport::default()
                    };
                }
            };

            let mut out = BundleCleanupReport::default();
            let mut candidates: Vec<(PathBuf, String, u64)> = Vec::new();
            for entry in entries {
                let entry = match entry {
                    Ok(e) => e,
                    Err(e) => {
                        tracing::warn!(
                            trigger = trigger_label,
                            error = %e,
                            "node upgrade bundle cleanup directory entry error"
                        );
                        out.errors += 1;
                        continue;
                    }
                };
                let ft = match entry.file_type() {
                    Ok(ft) => ft,
                    Err(e) => {
                        tracing::warn!(
                            trigger = trigger_label,
                            path = %entry.path().display(),
                            error = %e,
                            "node upgrade bundle cleanup failed to inspect file type"
                        );
                        out.errors += 1;
                        continue;
                    }
                };
                if !ft.is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if !is_content_addressed_bundle(&name) {
                    continue;
                }
                let len = match entry.metadata() {
                    Ok(m) => m.len(),
                    Err(e) => {
                        tracing::warn!(
                            trigger = trigger_label,
                            path = %entry.path().display(),
                            error = %e,
                            "node upgrade bundle cleanup failed to read file metadata"
                        );
                        out.errors += 1;
                        continue;
                    }
                };
                candidates.push((entry.path(), name, len));
            }
            if candidates.is_empty() {
                return out;
            }

            let pinned_before: HashSet<String> = {
                let guard = pins.lock().unwrap_or_else(|e| e.into_inner());
                guard.keys().cloned().collect()
            };
            let live_rows = match store.read(|r| store_nodes::upgrade_live_bundles(r)) {
                Ok(rows) => rows,
                Err(e) => {
                    tracing::warn!(
                        trigger = trigger_label,
                        error = %e,
                        "node upgrade bundle cleanup failed to query live upgrade rows"
                    );
                    out.errors += 1;
                    return out;
                }
            };
            let mut live_names: HashSet<String> = HashSet::new();
            for (file, sha) in live_rows {
                if let Some(checked) = checked_archive_path(&data_dir, &file)
                    && let Some(fname) = checked.file_name().and_then(|s| s.to_str())
                {
                    live_names.insert(fname.to_string());
                }
                let sha_trimmed = sha.trim().to_ascii_lowercase();
                if sha_trimmed.len() == 64 && sha_trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                    live_names.insert(format!("{sha_trimmed}.tar.gz"));
                }
            }

            for (path, name, len) in candidates {
                let guard = pins.lock().unwrap_or_else(|e| e.into_inner());
                if pinned_before.contains(&name)
                    || guard.contains_key(&name)
                    || live_names.contains(&name)
                {
                    out.kept_files += 1;
                    continue;
                }
                match std::fs::remove_file(&path) {
                    Ok(()) => {
                        out.removed_files += 1;
                        out.reclaimed_bytes = out.reclaimed_bytes.saturating_add(len);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        tracing::warn!(
                            trigger = trigger_label,
                            path = %path.display(),
                            error = %e,
                            "node upgrade bundle cleanup failed to remove unused bundle"
                        );
                        out.errors += 1;
                    }
                }
            }
            out
        })
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(trigger = trigger_label, error = %e, "node upgrade bundle cleanup task failed");
            BundleCleanupReport {
                errors: 1,
                ..BundleCleanupReport::default()
            }
        });

        if report.removed_files > 0 {
            metrics::counter!(
                "steve_hub_node_upgrade_bundle_cleanup_removed_total",
                "trigger" => trigger_label,
            )
            .increment(report.removed_files);
        }
        if report.reclaimed_bytes > 0 {
            metrics::counter!("steve_hub_node_upgrade_bundle_cleanup_reclaimed_bytes_total",)
                .increment(report.reclaimed_bytes);
        }
        if report.errors > 0 {
            metrics::counter!("steve_hub_node_upgrade_bundle_cleanup_errors_total")
                .increment(report.errors);
        }
        report
    }

    /// Settles upgrades a Hub restart left unfinished, from the Node's own state.
    pub async fn settle_open(self: &Arc<Self>) {
        let store = self.store.clone();
        let open =
            tokio::task::spawn_blocking(move || store.read(|r| store_nodes::upgrades_open(r)))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
        for row in open {
            let me = self.clone();
            tokio::spawn(async move { me.settle(row).await });
        }
        self.cleanup_unused_bundles(BundleCleanupTrigger::Startup)
            .await;
    }

    async fn settle(&self, row: UpgradeRow) {
        let op = row.operation_id.clone();
        let (Ok(node), Ok(operation)) = (
            NodeId::new(row.node_id.clone()),
            OperationId::new(op.clone()),
        ) else {
            return;
        };
        let d = self.fleet.discovery(&node);
        let limit = self.timing.health + Duration::from_secs(10 * 60);
        let s = self.wait(&*d, &operation, limit, |_| true).await;
        let observed = self
            .look(&row.node_id)
            .await
            .and_then(|seen| seen.build)
            .is_some_and(|b| {
                store_nodes::upgrade_build_matches(
                    &b.version,
                    &b.commit,
                    &row.version,
                    &row.commit_sha,
                )
            });
        let default_step = step_for_hub_phase(&row.phase);
        let (phase, error, failure) = match s {
            _ if observed => ("succeeded".to_string(), None, None),
            None => {
                let failure = NodeUpgradeFailure::new(
                    default_step,
                    NodeUpgradeFailureCode::HubRestartedUnknown,
                    false,
                );
                (
                    "unknown".to_string(),
                    Some("the hub restarted; the node never said".to_string()),
                    Some(failure),
                )
            }
            Some(s) if s.phase == "staged" || s.phase == "staging" => {
                self.send_abandon_best_effort(
                    &*d,
                    &operation,
                    &op,
                    &row.node_id,
                    AbandonSite::Settle,
                )
                .await;
                let step = if s.phase == "staged" && default_step == NodeUpgradeStep::Staging {
                    NodeUpgradeStep::Draining
                } else {
                    default_step
                };
                let failure =
                    NodeUpgradeFailure::new(step, NodeUpgradeFailureCode::HubRestarted, false);
                (
                    "failed".into(),
                    Some("the hub restarted during the upgrade".to_string()),
                    Some(failure),
                )
            }
            Some(s) if s.is_terminal() => {
                if s.phase == "succeeded" {
                    (s.phase.clone(), s.error.clone(), None)
                } else {
                    let (msg, failure) = classify_node_failure(
                        s.failure,
                        s.error.as_deref(),
                        &s.phase,
                        default_step,
                        None,
                    );
                    (
                        s.phase.clone(),
                        (!msg.is_empty()).then_some(msg),
                        Some(failure),
                    )
                }
            }
            // switching or linked: it ends on its own
            Some(_) => match self
                .wait(&*d, &operation, limit, |p| {
                    NodeUpgradeState::TERMINAL.contains(&p)
                })
                .await
            {
                Some(s) => {
                    if s.phase == "succeeded" {
                        (s.phase.clone(), s.error.clone(), None)
                    } else {
                        let (msg, failure) = classify_node_failure(
                            s.failure,
                            s.error.as_deref(),
                            &s.phase,
                            NodeUpgradeStep::Switching,
                            None,
                        );
                        (
                            s.phase.clone(),
                            (!msg.is_empty()).then_some(msg),
                            Some(failure),
                        )
                    }
                }
                None => {
                    let failure = NodeUpgradeFailure::new(
                        NodeUpgradeStep::Switching,
                        NodeUpgradeFailureCode::SwitchUnknown,
                        false,
                    );
                    (
                        "unknown".into(),
                        Some("the node did not say how the switch ended".to_string()),
                        Some(failure),
                    )
                }
            },
        };
        self.finish(
            &op,
            &row.node_id,
            &row.version,
            &row.commit_sha,
            &phase,
            error,
            failure.as_ref(),
        )
        .await;
    }

    /// Periodic upgrade sweep across all linked active remote Nodes: probes each Node's build,
    /// reconciles any stale pre-switch `staging`/`staged` record against the latest Hub-settled
    /// row regardless of policy (`auto`, `notify`, `off`), and runs one pass of the `auto` policy
    /// (including bounded automatic retries for retryable staging transfer interruptions).
    pub async fn sweep(self: &Arc<Self>) {
        let Some(hub) = self.hub.clone() else { return };
        let store = self.store.clone();
        let rows = tokio::task::spawn_blocking(move || {
            store.read(|c| {
                let default = store_nodes::upgrade_default(c)?;
                Ok::<_, steve_store::StoreError>(
                    store_nodes::list_live(c)?
                        .into_iter()
                        .filter(|n| !n.local && n.state == "active")
                        .map(|n| {
                            let policy =
                                n.upgrade_policy.clone().unwrap_or_else(|| default.clone());
                            (n, policy)
                        })
                        .collect::<Vec<_>>(),
                )
            })
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
        let tasks = rows
            .into_iter()
            .filter(|(n, _)| self.fleet.link_snapshot(&n.node_id).linked())
            .map(|(n, policy)| {
                let me = self.clone();
                let hub = hub.clone();
                async move {
                    let seen = me.look(&n.node_id).await;
                    me.reconcile_abandon(&n.node_id).await;
                    if policy != "auto" || !me.assess(seen.as_ref()).can_upgrade() {
                        return;
                    }
                    let (store, node_id, hub_version, hub_commit) = (
                        me.store.clone(),
                        n.node_id.clone(),
                        hub.version.clone(),
                        hub.commit.clone(),
                    );
                    let Ok(Ok(Some((current_policy, latest, attempts)))) =
                        tokio::task::spawn_blocking(move || {
                            store.read(|c| {
                                let Some(node) = store_nodes::get(c, &node_id)? else {
                                    return Ok::<_, steve_store::StoreError>(None);
                                };
                                if node.local || node.state != "active" {
                                    return Ok(None);
                                }
                                let default = store_nodes::upgrade_default(c)?;
                                let current_policy = node.upgrade_policy.unwrap_or(default);
                                let latest = store_nodes::upgrade_latest(c, &node_id)?;
                                let attempts = store_nodes::upgrade_attempts_for_build(
                                    c,
                                    &node_id,
                                    &hub_version,
                                    &hub_commit,
                                )?;
                                Ok(Some((current_policy, latest, attempts)))
                            })
                        })
                        .await
                    else {
                        return;
                    };
                    if current_policy != "auto" {
                        return;
                    }
                    let mut auto_retry_attempt: Option<usize> = None;
                    if let Some(l) = latest.as_ref() {
                        if !UPGRADE_DONE.contains(&l.phase.as_str()) {
                            return;
                        }
                        if store_nodes::upgrade_build_matches(
                            &l.version,
                            &l.commit_sha,
                            &hub.version,
                            &hub.commit,
                        ) {
                            match should_auto_retry_build(l, attempts) {
                                AutoRetryDecision::Retry { next_attempt } => {
                                    auto_retry_attempt = Some(next_attempt);
                                }
                                AutoRetryDecision::Exhausted | AutoRetryDecision::NonRetryable => {
                                    return;
                                }
                            }
                        }
                    }
                    match me
                        .start(&n.node_id, NODE_UPGRADE_REQUESTER_HUB, false)
                        .await
                    {
                        Ok(op) => {
                            if let Some(attempt) = auto_retry_attempt {
                                metrics::counter!(
                                    "steve_hub_node_upgrade_auto_retries_total",
                                    "outcome" => "started",
                                )
                                .increment(1);
                                tracing::info!(
                                    node = n.node_id,
                                    op,
                                    attempt,
                                    max_attempts = NODE_UPGRADE_AUTO_RETRY_MAX_ATTEMPTS,
                                    "automatically retrying failed Node upgrade transfer"
                                );
                            } else {
                                tracing::info!(
                                    node = n.node_id,
                                    op,
                                    "upgrading the node to the hub's release"
                                );
                            }
                        }
                        Err(e) => {
                            if auto_retry_attempt.is_some() {
                                metrics::counter!(
                                    "steve_hub_node_upgrade_auto_retries_total",
                                    "outcome" => "start_failed",
                                )
                                .increment(1);
                            }
                            tracing::debug!(node = n.node_id, "node upgrade not started: {e}");
                        }
                    }
                }
            });
        futures::future::join_all(tasks).await;
        self.cleanup_unused_bundles(BundleCleanupTrigger::Sweep)
            .await;
    }

    /// Keeps Nodes on the Hub's release while the Hub runs (`auto` policy), first settling what a
    /// restart left.
    pub async fn follow(self: Arc<Self>) {
        self.settle_open().await;
        tokio::time::sleep(Duration::from_secs(30)).await;
        loop {
            self.sweep().await;
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    }

    /// What Devices shows for a Node, evaluated against `link` so callers combine `linked`,
    /// `link_mode`, and `protocol_older` from one atomic snapshot, with optional pre-fetched
    /// attempt count for failed-build auto-retry display.
    pub fn view(
        &self,
        node: &steve_store::nodes::NodeRow,
        default: &str,
        latest: Option<&UpgradeRow>,
        requester: Option<&UpgradeRequester>,
        link: &super::LinkSnapshot,
        attempts_for_build: Option<usize>,
    ) -> Value {
        let seen = self.seen(&node.node_id);
        let current_gen = link.generation;
        let linked = link.linked();
        let probe_failed = current_gen.is_some_and(|g| {
            self.stale
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&node.node_id)
                == Some(&g)
        });
        let generation_matches = |s: &Seen| current_gen == Some(s.generation);
        let stale = seen.as_ref().is_some_and(|s| {
            !linked
                || !generation_matches(s)
                || probe_failed
                || now().saturating_sub(s.at) > BUILD_PROBE_FRESH_MS
        });
        let assessment = self.assess(seen.as_ref().filter(|s| generation_matches(s)));
        let link_mode = link.link_mode;
        let protocol_older = link.protocol_older;
        let effective_policy = node.upgrade_policy.as_deref().unwrap_or(default);
        let auto_retry = latest
            .filter(|r| {
                r.phase == "failed"
                    && r.failure
                        .as_ref()
                        .is_some_and(NodeUpgradeFailure::is_auto_retryable_transfer_failure)
                    && self.hub.as_ref().is_none_or(|hub| {
                        store_nodes::upgrade_build_matches(
                            &r.version,
                            &r.commit_sha,
                            &hub.version,
                            &hub.commit,
                        )
                    })
            })
            .and_then(|_| {
                let attempts = attempts_for_build?;
                Some(json!({
                    "attempts": attempts,
                    "max_attempts": NODE_UPGRADE_AUTO_RETRY_MAX_ATTEMPTS,
                    "will_retry": effective_policy == "auto" && attempts < NODE_UPGRADE_AUTO_RETRY_MAX_ATTEMPTS,
                }))
            });
        let transfer = latest
            .filter(|r| r.phase == "staging")
            .and_then(|r| self.transfers.snapshot(&r.operation_id));
        let latest_view = latest.map(|r| {
            let mut v = serde_json::to_value(r).unwrap_or(Value::Null);
            if let Some(obj) = v.as_object_mut() {
                obj.insert(
                    "requested_by_self".to_string(),
                    json!(requester.is_some_and(|q| q.is_self)),
                );
                obj.insert(
                    "requested_by_name".to_string(),
                    json!(requester.and_then(|q| q.name.as_deref())),
                );
            }
            v
        });
        json!({
            "build": seen.as_ref().and_then(|s| s.build.clone()),
            "checked_at": seen.as_ref().map(|s| s.at),
            "stale": stale,
            "policy": effective_policy,
            "own_policy": node.upgrade_policy,
            "rate_limit_bps": node.upgrade_rate_limit_bps,
            "auto_retry": auto_retry,
            "can": assessment.can_upgrade(),
            "reason": assessment.as_code(),
            "link_mode": link_mode,
            "protocol_older": protocol_older,
            "latest": latest_view,
            "transfer": transfer,
        })
    }
}

/// A Hub installed from a runtime archive has no CLI in its release. In that case use the same
/// verified installer source as for a different platform, never an older release's CLI.
/// The future is lazy: a complete local release needs neither network nor an installer mirror.
async fn upgrade_archive(
    build: &BuildIdentity,
    local: Option<PathBuf>,
    installer: impl std::future::Future<Output = anyhow::Result<Vec<u8>>>,
) -> anyhow::Result<Vec<u8>> {
    use anyhow::Context;
    if let Some(release) = local.filter(|r| r.join("bin/steve").is_file()) {
        let build = build.clone();
        return tokio::task::spawn_blocking(move || own_bundle(&release, &build)).await?;
    }
    installer.await.context("a complete Node upgrade requires this release's verified installer; check the release source or STEVE_NODE_INSTALLERS for an offline Hub")
}

/// A Node bundle of the Hub's own release: the Node and maintenance CLI switch and roll back
/// together. The runtime archive's allowlist is not changed by this.
fn own_bundle(release: &Path, build: &BuildIdentity) -> anyhow::Result<Vec<u8>> {
    use anyhow::Context;
    let mut manifest: Value =
        serde_json::from_slice(&std::fs::read(release.join("release.json"))?)?;
    anyhow::ensure!(
        manifest["version"] == build.version.as_str()
            && manifest["commit"] == build.commit.as_str(),
        "the hub's release directory is not the running release"
    );
    manifest["cli_protocol"] = json!(2);
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::default(),
    ));
    let mut add = |name: &str, data: &[u8], mode: u32| -> std::io::Result<()> {
        let mut h = tar::Header::new_ustar();
        h.set_size(data.len() as u64);
        h.set_mode(mode);
        h.set_entry_type(tar::EntryType::Regular);
        h.set_mtime(0);
        tar.append_data(&mut h, name, data)
    };
    add("release.json", &serde_json::to_vec(&manifest)?, 0o644)?;
    for name in ["bin/steve-node", "bin/steve"] {
        let bytes = std::fs::read(release.join(name)).with_context(|| {
            format!("Hub release lacks {name}; use the complete verified installer for this release before upgrading Nodes")
        })?;
        add(name, &bytes, 0o755)?;
    }
    Ok(tar.into_inner()?.finish()?)
}

fn checked_archive_path(data_dir: &Path, raw: &str) -> Option<PathBuf> {
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    path.starts_with(data_dir.join("node-upgrades"))
        .then_some(path)
}

/// `blob.fetch` of an upgrade archive: granted to the Node the upgrade is for, under its
/// operation, while it stages.
#[allow(clippy::too_many_arguments)]
pub fn read_chunk(
    store: &Store,
    data_dir: &Path,
    node: &NodeId,
    operation: &OperationId,
    id: &ArtifactId,
    offset: u64,
    max: u32,
    transfers: Option<&TransferBoard>,
) -> ApiResult<ReadChunk> {
    use std::io::{Read, Seek, SeekFrom};
    let denied = || Error::new(Code::Forbidden, "artifact not granted to this operation");
    let row = store
        .read(|c| store_nodes::upgrade_get(c, operation.as_str()))
        .map_err(|e| Error::new(Code::Internal, e.to_string()))?
        .ok_or_else(denied)?;
    let Some(path) = checked_archive_path(data_dir, &row.file) else {
        return Err(denied());
    };
    if row.node_id != node.as_str()
        || row.artifact != id.as_str()
        || row.phase != "staging"
        || row.size <= 0
    {
        return Err(denied());
    }
    if max == 0 || offset > row.size as u64 {
        return Err(Error::new(Code::Invalid, "bad read"));
    }
    let mut f = std::fs::File::open(&path)
        .map_err(|_| Error::new(Code::Conflict, "the upgrade archive is gone"))?;
    let size = f
        .metadata()
        .map_err(|e| Error::new(Code::Internal, e.to_string()))?
        .len();
    if size != row.size as u64 {
        return Err(Error::new(Code::Conflict, "the upgrade archive changed"));
    }
    f.seek(SeekFrom::Start(offset))
        .map_err(|e| Error::new(Code::Internal, e.to_string()))?;
    let len = (max.min(256 * 1024) as u64).min(size - offset) as usize;
    let mut bytes = vec![0; len];
    f.read_exact(&mut bytes)
        .map_err(|e| Error::new(Code::Internal, e.to_string()))?;
    if let Some(board) = transfers {
        board.record_chunk(
            operation.as_str(),
            NodeUpgradeTransferPath::Link,
            offset,
            len as u64,
            size,
        );
    }
    Ok(ReadChunk {
        offset,
        eof: offset + len as u64 == size,
        bytes,
    })
}

// The owner's routes (`/api/nodes/...`).

use axum::Json;
use axum::extract::{Path as UrlPath, State};
use axum::response::Response;
use steve_modules::Caller;

use super::NodeService;
use crate::error::json_response;

fn err(status: u16, e: &str) -> Response {
    json_response(status, &json!({ "error": e }))
}

#[derive(serde::Deserialize, Default)]
pub struct StartBody {
    #[serde(default)]
    force: bool,
}

/// `POST /api/nodes/{id}/upgrade` `{force?}`: upgrade the Node to the Hub's release now.
pub async fn start(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    UrlPath(id): UrlPath<String>,
    body: Option<Json<StartBody>>,
) -> Response {
    let Some(up) = svc.upgrades.get().cloned() else {
        return err(409, "off");
    };
    let (store, me, node) = (svc.store.clone(), caller.me.clone(), id.clone());
    let mine = tokio::task::spawn_blocking(move || {
        store.read(|c| store_nodes::get(c, &node)).ok().flatten()
    })
    .await
    .ok()
    .flatten()
    .is_some_and(|n| n.owner == me && !n.local && n.state == "active");
    if !mine || !crate::api::is_hub_admin_async(&svc.store, &caller.me).await {
        return err(403, "denied");
    }
    let force = body.map(|b| b.0.force).unwrap_or(false);
    match up.start(&id, &caller.me, force).await {
        Ok(op) => json_response(202, &json!({ "operation": op })),
        Err(ref why @ UpgradeStartError::Internal(ref detail)) => {
            tracing::warn!(node = %id, error = %detail, "failed to start node upgrade");
            err(500, why.as_code())
        }
        Err(why) => err(409, why.as_code()),
    }
}

/// `POST /api/nodes/{id}/upgrade/switch`: the Node's upgrade (or colocated local Node drain)
/// stops waiting for running turns and switches now (the instance owner only). Never starts an upgrade.
pub async fn switch_now(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if !crate::api::is_hub_admin_async(&svc.store, &caller.me).await {
        return err(403, "denied");
    }
    if id == crate::wire::local_service::NODE_ID {
        return match svc.local_status.request_switch_now(&svc.store) {
            Ok(op) => json_response(202, &json!({ "operation": op })),
            Err(why) => err(409, why),
        };
    }
    let Some(up) = svc.upgrades.get().cloned() else {
        return err(409, "off");
    };
    match up.switch_now(&id).await {
        Ok(op) => json_response(202, &json!({ "operation": op })),
        Err(why) => err(409, &why),
    }
}

/// `POST /api/nodes/{id}/upgrade/cancel`: cancels an active pre-switch upgrade on `id` (Hub admin
/// only), marking it `abandoned`, terminating active transfer streams, and telling the Node to
/// abandon its staged release while retaining any `.partial` download.
pub async fn cancel(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if !crate::api::is_hub_admin_async(&svc.store, &caller.me).await {
        metrics::counter!(
            "steve_hub_node_upgrade_cancel_total",
            "outcome" => "forbidden",
        )
        .increment(1);
        return err(403, "denied");
    }
    if id == crate::wire::local_service::NODE_ID {
        metrics::counter!(
            "steve_hub_node_upgrade_cancel_total",
            "outcome" => "not_cancellable",
        )
        .increment(1);
        return err(409, "not_cancellable");
    }
    let Some(up) = svc.upgrades.get().cloned() else {
        metrics::counter!(
            "steve_hub_node_upgrade_cancel_total",
            "outcome" => "off",
        )
        .increment(1);
        return err(409, "off");
    };
    match up.cancel(&id, Some(&caller.me)).await {
        Ok(op) => {
            metrics::counter!(
                "steve_hub_node_upgrade_cancel_total",
                "outcome" => "ok",
            )
            .increment(1);
            json_response(202, &json!({ "operation": op }))
        }
        Err(UpgradeCancelError::NotUpgrading) => {
            metrics::counter!(
                "steve_hub_node_upgrade_cancel_total",
                "outcome" => "not_upgrading",
            )
            .increment(1);
            err(409, "not_upgrading")
        }
        Err(UpgradeCancelError::AlreadySwitching) => {
            metrics::counter!(
                "steve_hub_node_upgrade_cancel_total",
                "outcome" => "switching",
            )
            .increment(1);
            err(409, "switching")
        }
        Err(UpgradeCancelError::Store(e)) => {
            tracing::error!(node = %id, error = %e, "node upgrade cancel store write failed");
            metrics::counter!(
                "steve_hub_node_upgrade_cancel_total",
                "outcome" => "error",
            )
            .increment(1);
            err(500, "internal")
        }
        Err(UpgradeCancelError::TaskFailed(e)) => {
            tracing::error!(node = %id, error = %e, "node upgrade cancel task failed");
            metrics::counter!(
                "steve_hub_node_upgrade_cancel_total",
                "outcome" => "error",
            )
            .increment(1);
            err(500, "internal")
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimitBody {
    bytes_per_sec: Option<i64>,
}

/// `PUT /api/nodes/{id}/upgrade/rate-limit` `{bytes_per_sec: u64 | null}`: sets or clears a
/// Node's Hub-enforced upgrade download bandwidth cap (Hub admin only).
pub async fn put_rate_limit(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<RateLimitBody>,
) -> Response {
    if !crate::api::is_hub_admin_async(&svc.store, &caller.me).await {
        return err(403, "denied");
    }
    if body.bytes_per_sec.is_some_and(|bps| {
        !(NODE_UPGRADE_RATE_LIMIT_MIN_BPS..=NODE_UPGRADE_RATE_LIMIT_MAX_BPS).contains(&bps)
    }) {
        return err(400, "invalid rate limit");
    }
    let (store, node_id, actor, bps) = (
        svc.store.clone(),
        id.clone(),
        caller.me.clone(),
        body.bytes_per_sec,
    );
    let updated = tokio::task::spawn_blocking(move || {
        store.write(|tx| {
            let ok = store_nodes::set_upgrade_rate_limit(tx, &node_id, bps)?;
            if ok {
                let detail = bps.map_or_else(|| "unlimited".to_string(), |v| v.to_string());
                store_nodes::audit(
                    tx,
                    Some(&node_id),
                    Some(&actor),
                    "upgrade_rate_limit",
                    Some(&detail),
                    now(),
                )?;
            }
            Ok::<_, steve_store::StoreError>(ok)
        })
    })
    .await;
    match updated {
        Ok(Ok(true)) => {
            let synced = body
                .bytes_per_sec
                .and_then(|v| u64::try_from(v).ok())
                .and_then(NonZeroU64::new);
            svc.fleet
                .upgrade_transfers()
                .sync_node_rate_limit(&id, synced);
            json_response(200, &json!({ "bytes_per_sec": body.bytes_per_sec }))
        }
        Ok(Ok(false)) => err(409, "not possible"),
        _ => err(500, "internal"),
    }
}

/// `GET /api/nodes/upgrade-default`, `PUT` `{policy}`: the Hub's default for Nodes without their
/// own policy (`auto` | `notify` | `off`); the GET also says how long an upgrade waits
/// (`drain_secs`, `health_secs`).
pub async fn get_default(State(svc): State<Arc<NodeService>>, _caller: Caller) -> Response {
    let store = svc.store.clone();
    match tokio::task::spawn_blocking(move || store.read(|r| store_nodes::upgrade_default(r))).await
    {
        Ok(Ok(p)) => {
            let up = svc.upgrades.get();
            json_response(
                200,
                &json!({
                    "policy": p,
                    "hub": up.and_then(|u| u.hub().cloned()),
                    // how long an upgrade waits for running turns, and for the new release to link
                    // before the Node goes back (STEVE_NODE_UPGRADE_DRAIN_SECS / _HEALTH_SECS)
                    "drain_secs": up.map(|u| u.timing.drain.as_secs()),
                    "health_secs": up.map(|u| u.timing.health.as_secs()),
                }),
            )
        }
        _ => err(500, "internal"),
    }
}

#[derive(serde::Deserialize)]
pub struct PolicyBody {
    policy: String,
}

pub async fn put_default(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    Json(b): Json<PolicyBody>,
) -> Response {
    if !crate::api::is_hub_admin_async(&svc.store, &caller.me).await {
        return err(403, "denied");
    }
    let store = svc.store.clone();
    let p = b.policy.clone();
    match tokio::task::spawn_blocking(move || {
        store.write(|tx| store_nodes::set_upgrade_default(tx, &p, now()))
    })
    .await
    {
        Ok(Ok(true)) => json_response(200, &json!({ "policy": b.policy })),
        Ok(Ok(false)) => err(400, "invalid policy"),
        _ => err(500, "internal"),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RangeSpec {
    Full,
    Partial(u64, u64),
    Unsatisfiable,
}

fn parse_u64_strict(s: &str) -> Option<u64> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse::<u64>().ok())
        .flatten()
}

fn parse_byte_range(raw: &str, total: u64) -> RangeSpec {
    let raw = raw.trim();
    let Some(prefix) = raw.get(..6) else {
        return RangeSpec::Full;
    };
    if !prefix.eq_ignore_ascii_case("bytes=") {
        return RangeSpec::Full;
    }
    let spec = raw[6..].trim();
    if spec.contains(',') {
        return RangeSpec::Full;
    }
    if total == 0 {
        return RangeSpec::Unsatisfiable;
    }
    let Some((start_s, end_s)) = spec.split_once('-') else {
        return RangeSpec::Full;
    };
    let (start_s, end_s) = (start_s.trim(), end_s.trim());
    if start_s.is_empty() {
        let Some(suffix) = parse_u64_strict(end_s) else {
            return RangeSpec::Full;
        };
        if suffix == 0 {
            return RangeSpec::Unsatisfiable;
        }
        let len = suffix.min(total);
        return RangeSpec::Partial(total - len, total - 1);
    }
    let Some(start) = parse_u64_strict(start_s) else {
        return RangeSpec::Full;
    };
    if start >= total {
        return RangeSpec::Unsatisfiable;
    }
    if end_s.is_empty() {
        return RangeSpec::Partial(start, total - 1);
    }
    let Some(end) = parse_u64_strict(end_s) else {
        return RangeSpec::Full;
    };
    if end < start {
        return RangeSpec::Full;
    }
    RangeSpec::Partial(start, end.min(total - 1))
}

async fn existing_archive_matches_sha(path: &Path, size: u64, expected_sha: &str) -> bool {
    let path = path.to_path_buf();
    let expected = expected_sha.to_string();
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let Ok(mut f) = std::fs::File::open(&path) else {
            return false;
        };
        let Ok(meta) = f.metadata() else {
            return false;
        };
        if !meta.is_file() || meta.len() != size {
            return false;
        }
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; SHA_VERIFY_BUF_BYTES];
        loop {
            match f.read(&mut buf) {
                Ok(0) => return hex::encode(hasher.finalize()) == expected,
                Ok(n) => hasher.update(&buf[..n]),
                Err(_) => return false,
            }
        }
    })
    .await
    .unwrap_or(false)
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(first)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum UpgradeHttpEndpoint {
    Archive,
    Progress,
}

impl UpgradeHttpEndpoint {
    fn metric_label(self) -> &'static str {
        match self {
            Self::Archive => "archive",
            Self::Progress => "progress",
        }
    }

    fn count(self, status: &'static str, reason: &'static str) {
        match self {
            Self::Archive => metrics::counter!(
                "steve_hub_node_upgrade_http_requests_total",
                "status" => status,
                "reason" => reason,
            )
            .increment(1),
            Self::Progress => metrics::counter!(
                "steve_hub_node_upgrade_progress_reports_total",
                "status" => status,
                "reason" => reason,
            )
            .increment(1),
        }
    }

    fn denied(self, reason: &'static str) -> Response {
        self.count("403", reason);
        StatusCode::FORBIDDEN.into_response()
    }

    fn not_staging(self) -> Response {
        self.count("409", "not_staging");
        err(409, "upgrade is no longer staging")
    }

    fn inactive_operation(self) -> Response {
        metrics::counter!(
            "steve_hub_node_upgrade_http_rate_limited_total",
            "endpoint" => self.metric_label(),
            "stage" => UpgradeRateLimitStage::InactiveOperation.as_str(),
        )
        .increment(1);
        self.not_staging()
    }

    fn rate_limited(self, wait: Duration) -> Response {
        self.count("429", "rate_limit");
        metrics::counter!(
            "steve_hub_node_upgrade_http_rate_limited_total",
            "endpoint" => self.metric_label(),
            "stage" => UpgradeRateLimitStage::VerifiedNode.as_str(),
        )
        .increment(1);
        let mut resp = err(429, "slow down");
        if let Ok(v) = HeaderValue::from_str(&retry_after_secs(wait).to_string()) {
            resp.headers_mut().insert(RETRY_AFTER, v);
        }
        resp
    }
}

/// Maximum JSON body size accepted by `POST /node/upgrades/{operation}/progress` (`{"received": u64}`).
const PROGRESS_BODY_MAX_BYTES: usize = 256;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct UpgradeProgressBody {
    received: u64,
}

struct AuthenticatedUpgradePeer {
    node_id: String,
    at_ms: i64,
    sig: Vec<u8>,
    pubkey: [u8; 32],
}

fn retry_after_secs(wait: Duration) -> u64 {
    (wait.as_secs() + u64::from(wait.subsec_nanos() > 0)).max(1)
}

async fn authenticate_upgrade_peer(
    svc: &NodeService,
    peer: Option<std::net::SocketAddr>,
    headers: &HeaderMap,
    operation: &str,
    endpoint: UpgradeHttpEndpoint,
) -> Result<AuthenticatedUpgradePeer, Box<Response>> {
    if !svc.ingress.allows(peer, headers) {
        return Err(Box::new(endpoint.denied("ingress")));
    }
    if headers.contains_key(AUTHORIZATION) || headers.contains_key(COOKIE) {
        return Err(Box::new(endpoint.denied("owner_credential")));
    }
    // Reject unknown or non-staging operations via a single in-memory lookup before reading
    // request bodies, querying SQLite, or verifying Ed25519 signatures. Operation IDs carry 96
    // random bits (`nup_` + 12 random bytes). Returning the exact same 409 Conflict body as a
    // verified non-staging check preserves terminal `stage_conflict` handling (and partial file
    // retention) when staging finishes or after a Hub restart, without touching any Node's quota.
    if !svc.fleet.upgrade_transfers().is_active(operation) {
        return Err(Box::new(endpoint.inactive_operation()));
    }
    let (Some(node_id), Some(at_raw), Some(sig_hex)) = (
        single_header(headers, identity::UPGRADE_FETCH_NODE_HEADER).filter(|s| !s.is_empty()),
        single_header(headers, identity::UPGRADE_FETCH_AT_HEADER),
        single_header(headers, identity::UPGRADE_FETCH_SIG_HEADER),
    ) else {
        return Err(Box::new(endpoint.denied("missing_headers")));
    };
    let (Ok(at_ms), Ok(sig)) = (at_raw.trim().parse::<i64>(), hex::decode(sig_hex.trim())) else {
        return Err(Box::new(endpoint.denied("malformed_headers")));
    };
    let hub_ms = now();
    if hub_ms.abs_diff(at_ms) > identity::UPGRADE_FETCH_MAX_SKEW_MS as u64 {
        endpoint.count("403", "clock_skew");
        return Err(Box::new(json_response(
            403,
            &json!(identity::UpgradeHttpRefusal::ClockSkew { hub_ms }),
        )));
    }
    let node_id = node_id.to_string();
    let (store, lookup_node) = (svc.store.clone(), node_id.clone());
    let link_key = tokio::task::spawn_blocking(move || {
        store.read(|r| steve_store::node_directory::link_key(r, &lookup_node))
    })
    .await;
    let pubkey = match link_key {
        Ok(Ok(Some(k))) => match <[u8; 32]>::try_from(k.as_slice()) {
            Ok(k) => k,
            Err(_) => return Err(Box::new(endpoint.denied("bad_pubkey"))),
        },
        Ok(Ok(None)) => return Err(Box::new(endpoint.denied("unknown_node"))),
        Ok(Err(e)) => {
            tracing::error!(node = %node_id, op = %operation, error = %e, "node upgrade link_key read failed");
            return Err(Box::new(err(500, "internal")));
        }
        Err(e) => {
            tracing::error!(node = %node_id, op = %operation, error = %e, "node upgrade link_key task failed");
            return Err(Box::new(err(500, "internal")));
        }
    };
    Ok(AuthenticatedUpgradePeer {
        node_id,
        at_ms,
        sig,
        pubkey,
    })
}

fn verify_and_limit_upgrade_request(
    svc: &NodeService,
    auth: &AuthenticatedUpgradePeer,
    msg: &[u8],
    operation: &str,
    endpoint: UpgradeHttpEndpoint,
) -> Result<(), Box<Response>> {
    if !identity::verify(&auth.pubkey, msg, &auth.sig) {
        return Err(Box::new(endpoint.denied("bad_signature")));
    }
    if let Err(wait) = svc
        .upgrade_limiter
        .check_verified(endpoint, &auth.node_id, operation)
    {
        return Err(Box::new(endpoint.rate_limited(wait)));
    }
    Ok(())
}

async fn load_staging_upgrade_and_rate_limit(
    store: &Store,
    node_id: &str,
    operation: &str,
    endpoint: UpgradeHttpEndpoint,
) -> Result<(UpgradeRow, Option<i64>), Box<Response>> {
    let (store, lookup_op, lookup_node) =
        (store.clone(), operation.to_string(), node_id.to_string());
    let loaded = match tokio::task::spawn_blocking(move || {
        store.read(|r| {
            Ok::<_, steve_store::StoreError>((
                store_nodes::upgrade_get(r, &lookup_op)?,
                store_nodes::upgrade_rate_limit(r, &lookup_node)?,
            ))
        })
    })
    .await
    {
        Ok(Ok((Some(row), rate_bps))) => (row, rate_bps),
        Ok(Ok((None, _))) => return Err(Box::new(endpoint.denied("unknown_operation"))),
        Ok(Err(e)) => {
            tracing::error!(node = %node_id, op = %operation, error = %e, "node upgrade row read failed");
            return Err(Box::new(err(500, "internal")));
        }
        Err(e) => {
            tracing::error!(node = %node_id, op = %operation, error = %e, "node upgrade row task failed");
            return Err(Box::new(err(500, "internal")));
        }
    };
    let (row, rate_bps) = loaded;
    if row.node_id != node_id {
        return Err(Box::new(endpoint.denied("wrong_node")));
    }
    if row.phase != "staging" || row.size <= 0 || row.sha256.is_empty() {
        return Err(Box::new(endpoint.not_staging()));
    }
    Ok((row, rate_bps))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PhaseProbe {
    StillStaging,
    LeftStaging,
    ReadError(String),
}

type PhaseChecker = Arc<dyn Fn(String) -> BoxFuture<'static, PhaseProbe> + Send + Sync>;

fn store_phase_checker(store: Store) -> PhaseChecker {
    Arc::new(move |op: String| {
        let store = store.clone();
        Box::pin(async move {
            match tokio::task::spawn_blocking(move || {
                store.read(|c| store_nodes::upgrade_get(c, &op))
            })
            .await
            {
                Ok(Ok(Some(row))) if row.phase == "staging" => PhaseProbe::StillStaging,
                Ok(Ok(_)) => PhaseProbe::LeftStaging,
                Ok(Err(e)) => PhaseProbe::ReadError(e.to_string()),
                Err(e) => PhaseProbe::ReadError(e.to_string()),
            }
        })
    })
}

struct ArchiveStreamState {
    node_id: String,
    op: String,
    file: tokio::fs::File,
    pos: u64,
    remaining: u64,
    total: u64,
    buf: Vec<u8>,
    cancel_rx: tokio::sync::watch::Receiver<bool>,
    check_phase: PhaseChecker,
    pending_check: Option<tokio::task::JoinHandle<PhaseProbe>>,
    transfers: Arc<TransferBoard>,
    last_check: tokio::time::Instant,
    started: std::time::Instant,
}

impl Drop for ArchiveStreamState {
    fn drop(&mut self) {
        if let Some(handle) = self.pending_check.take() {
            handle.abort();
        }
    }
}

fn handle_phase_probe(
    op: &str,
    probe: Result<PhaseProbe, tokio::task::JoinError>,
    started: std::time::Instant,
) -> Result<(), std::io::Error> {
    let probe = match probe {
        Ok(p) => p,
        Err(e) => PhaseProbe::ReadError(e.to_string()),
    };
    match probe {
        PhaseProbe::StillStaging => Ok(()),
        PhaseProbe::LeftStaging => {
            metrics::histogram!(
                "steve_hub_node_upgrade_http_stream_duration_seconds",
                "outcome" => "cancelled",
            )
            .record(started.elapsed().as_secs_f64());
            Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "upgrade left staging",
            ))
        }
        PhaseProbe::ReadError(why) => {
            tracing::warn!(
                op = %op,
                error = %why,
                "node upgrade stream phase recheck failed; keeping stream open"
            );
            crate::metrics::once!(
                counter "steve_hub_node_upgrade_http_phase_check_errors_total"
            )
            .increment(1);
            Ok(())
        }
    }
}

async fn next_archive_chunk(
    mut state: ArchiveStreamState,
) -> Result<Option<(axum::body::Bytes, ArchiveStreamState)>, std::io::Error> {
    let aborted = || {
        std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "upgrade left staging",
        )
    };
    loop {
        if state.remaining == 0 {
            metrics::histogram!(
                "steve_hub_node_upgrade_http_stream_duration_seconds",
                "outcome" => "ok",
            )
            .record(state.started.elapsed().as_secs_f64());
            return Ok(None);
        }
        if *state.cancel_rx.borrow() {
            metrics::histogram!(
                "steve_hub_node_upgrade_http_stream_duration_seconds",
                "outcome" => "cancelled",
            )
            .record(state.started.elapsed().as_secs_f64());
            return Err(aborted());
        }
        // Poll the background DB phase check only between chunk reads rather than inside `select!`:
        // `tokio::fs::File::read` runs inside `spawn_blocking` and advances the OS cursor, so
        // dropping an in-flight read on a non-fatal probe completion would skip bytes silently.
        if state
            .pending_check
            .as_ref()
            .is_some_and(tokio::task::JoinHandle::is_finished)
        {
            let handle = state.pending_check.take().expect("checked");
            state.last_check = tokio::time::Instant::now();
            handle_phase_probe(&state.op, handle.await, state.started)?;
        } else if state.pending_check.is_none()
            && state.last_check.elapsed() >= STREAM_PHASE_CHECK_INTERVAL
        {
            state.pending_check = Some(tokio::spawn((state.check_phase)(state.op.clone())));
            tokio::task::yield_now().await;
            if state
                .pending_check
                .as_ref()
                .is_some_and(tokio::task::JoinHandle::is_finished)
            {
                let handle = state.pending_check.take().expect("checked");
                state.last_check = tokio::time::Instant::now();
                handle_phase_probe(&state.op, handle.await, state.started)?;
            }
        }
        let max_chunk = state
            .transfers
            .max_chunk_bytes_for(&state.node_id, STREAM_CHUNK_BYTES);
        let to_read = (state.remaining as usize).min(max_chunk);
        tokio::select! {
            biased;
            changed = state.cancel_rx.changed() => {
                if changed.is_err() || *state.cancel_rx.borrow() {
                    metrics::histogram!(
                        "steve_hub_node_upgrade_http_stream_duration_seconds",
                        "outcome" => "cancelled",
                    )
                    .record(state.started.elapsed().as_secs_f64());
                    return Err(aborted());
                }
            }
            read_res = state.file.read(&mut state.buf[..to_read]) => {
                let n = match read_res {
                    Ok(n) => n,
                    Err(e) => {
                        metrics::histogram!(
                            "steve_hub_node_upgrade_http_stream_duration_seconds",
                            "outcome" => "io_error",
                        )
                        .record(state.started.elapsed().as_secs_f64());
                        return Err(e);
                    }
                };
                if n == 0 {
                    metrics::histogram!(
                        "steve_hub_node_upgrade_http_stream_duration_seconds",
                        "outcome" => "truncated",
                    )
                    .record(state.started.elapsed().as_secs_f64());
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "archive truncated on disk",
                    ));
                }
                if let Some(wait) = state.transfers.pace_chunk(
                    &state.node_id,
                    NodeUpgradeTransferPath::Http,
                    n as u64,
                    tokio::time::Instant::now(),
                ) && !wait.is_zero()
                {
                    tokio::select! {
                        biased;
                        changed = state.cancel_rx.changed() => {
                            if changed.is_err() || *state.cancel_rx.borrow() {
                                metrics::histogram!(
                                    "steve_hub_node_upgrade_http_stream_duration_seconds",
                                    "outcome" => "cancelled",
                                )
                                .record(state.started.elapsed().as_secs_f64());
                                return Err(aborted());
                            }
                        }
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
                state.transfers.record_chunk(
                    &state.op,
                    NodeUpgradeTransferPath::Http,
                    state.pos,
                    n as u64,
                    state.total,
                );
                let chunk = axum::body::Bytes::copy_from_slice(&state.buf[..n]);
                state.pos += n as u64;
                state.remaining -= n as u64;
                return Ok(Some((chunk, state)));
            }
        }
    }
}

/// `GET /node/upgrades/{operation}`: streams the upgrade archive to the authenticated paired
/// Node during `staging` with HTTP `Range` support. Cookies and bearer tokens are always refused.
pub async fn serve_archive(
    State(svc): State<Arc<NodeService>>,
    method: axum::http::Method,
    Peer(peer): Peer,
    headers: HeaderMap,
    UrlPath(operation): UrlPath<String>,
) -> Response {
    let endpoint = UpgradeHttpEndpoint::Archive;
    let auth = match authenticate_upgrade_peer(&svc, peer, &headers, &operation, endpoint).await {
        Ok(a) => a,
        Err(resp) => return *resp,
    };
    let msg = identity::upgrade_fetch_message(&svc.hub_id, &auth.node_id, &operation, auth.at_ms);
    if let Err(resp) = verify_and_limit_upgrade_request(&svc, &auth, &msg, &operation, endpoint) {
        return *resp;
    }
    let (row, rate_bps) =
        match load_staging_upgrade_and_rate_limit(&svc.store, &auth.node_id, &operation, endpoint)
            .await
        {
            Ok(loaded) => loaded,
            Err(resp) => return *resp,
        };
    let Some(checked) = checked_archive_path(svc.fleet.data_dir(), &row.file) else {
        return endpoint.denied("bad_path");
    };
    let upgrades_dir = svc.fleet.data_dir().join("node-upgrades");
    let Ok(canon_dir) = tokio::fs::canonicalize(&upgrades_dir).await else {
        return err(409, "the upgrade archive is gone");
    };
    let Ok(canon_file) = tokio::fs::canonicalize(&checked).await else {
        return err(409, "the upgrade archive is gone");
    };
    if !canon_file.starts_with(&canon_dir) {
        return endpoint.denied("bad_path");
    }
    let mut file = match tokio::fs::File::open(&canon_file).await {
        Ok(f) => f,
        Err(_) => return err(409, "the upgrade archive is gone"),
    };
    let Ok(meta) = file.metadata().await else {
        return err(500, "internal");
    };
    let total = meta.len();
    if !meta.is_file() || total != row.size as u64 {
        return err(409, "the upgrade archive changed");
    }

    let etag = format!("\"{}\"", row.sha256);
    let if_range_matches = match headers.get_all(IF_RANGE).iter().count() {
        0 => true,
        1 => single_header(&headers, IF_RANGE.as_str()).is_some_and(|v| v.trim() == etag),
        _ => false,
    };
    let range = if !if_range_matches {
        RangeSpec::Full
    } else if let Some(raw) = single_header(&headers, RANGE.as_str()) {
        parse_byte_range(raw, total)
    } else {
        RangeSpec::Full
    };

    let (status, start, end) = match range {
        RangeSpec::Full => (StatusCode::OK, 0, total - 1),
        RangeSpec::Partial(s, e) => (StatusCode::PARTIAL_CONTENT, s, e),
        RangeSpec::Unsatisfiable => {
            endpoint.count("416", "unsatisfiable_range");
            let mut resp = Response::new(axum::body::Body::empty());
            *resp.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
            let h = resp.headers_mut();
            if let Ok(v) = HeaderValue::from_str(&format!("bytes */{total}")) {
                h.insert(CONTENT_RANGE, v);
            }
            h.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            if let Ok(v) = HeaderValue::from_str(&etag) {
                h.insert(ETAG, v);
            }
            return resp;
        }
    };

    let content_len = end - start + 1;
    let transfers = svc.fleet.upgrade_transfers();
    transfers.sync_node_rate_limit(
        &auth.node_id,
        rate_bps
            .and_then(|v| u64::try_from(v).ok())
            .and_then(NonZeroU64::new),
    );
    let body = if method == axum::http::Method::HEAD {
        if !transfers.is_active(&operation) {
            return endpoint.not_staging();
        }
        axum::body::Body::empty()
    } else {
        let Some(cancel_rx) = transfers.open_http(&operation, start) else {
            return endpoint.not_staging();
        };
        if file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
            return err(500, "internal");
        }
        let state = ArchiveStreamState {
            node_id: auth.node_id,
            op: operation,
            file,
            pos: start,
            remaining: content_len,
            total,
            buf: vec![0u8; STREAM_CHUNK_BYTES],
            cancel_rx,
            check_phase: store_phase_checker(svc.store.clone()),
            pending_check: None,
            transfers,
            last_check: tokio::time::Instant::now(),
            started: std::time::Instant::now(),
        };
        axum::body::Body::from_stream(futures::stream::try_unfold(state, next_archive_chunk))
    };
    endpoint.count(
        if status == StatusCode::PARTIAL_CONTENT {
            "206"
        } else {
            "200"
        },
        "ok",
    );

    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    h.insert(CONTENT_TYPE, HeaderValue::from_static("application/gzip"));
    h.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(v) = HeaderValue::from_str(&etag) {
        h.insert(ETAG, v);
    }
    if let Ok(v) = HeaderValue::from_str(&content_len.to_string()) {
        h.insert(CONTENT_LENGTH, v);
    }
    if status == StatusCode::PARTIAL_CONTENT
        && let Ok(v) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total}"))
    {
        h.insert(CONTENT_RANGE, v);
    }
    resp
}

/// `POST /node/upgrades/{operation}/progress`: records the paired Node's monotonically advancing
/// received byte count while `operation` is actively `staging`, refreshing the Hub's stall watchdog.
pub async fn report_progress(
    State(svc): State<Arc<NodeService>>,
    Peer(peer): Peer,
    headers: HeaderMap,
    UrlPath(operation): UrlPath<String>,
    body: axum::body::Body,
) -> Response {
    let endpoint = UpgradeHttpEndpoint::Progress;
    let auth = match authenticate_upgrade_peer(&svc, peer, &headers, &operation, endpoint).await {
        Ok(a) => a,
        Err(resp) => return *resp,
    };
    let raw = match axum::body::to_bytes(body, PROGRESS_BODY_MAX_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            endpoint.count("400", "bad_body");
            return err(400, "invalid progress payload");
        }
    };
    let parsed: UpgradeProgressBody = match serde_json::from_slice(&raw) {
        Ok(p) => p,
        Err(_) => {
            endpoint.count("400", "bad_body");
            return err(400, "invalid progress payload");
        }
    };
    let msg = identity::upgrade_progress_message(
        &svc.hub_id,
        &auth.node_id,
        &operation,
        auth.at_ms,
        parsed.received,
    );
    if let Err(resp) = verify_and_limit_upgrade_request(&svc, &auth, &msg, &operation, endpoint) {
        return *resp;
    }
    let (row, _) =
        match load_staging_upgrade_and_rate_limit(&svc.store, &auth.node_id, &operation, endpoint)
            .await
        {
            Ok(loaded) => loaded,
            Err(resp) => return *resp,
        };
    if parsed.received > row.size as u64 {
        endpoint.count("400", "out_of_range");
        return err(400, "received exceeds archive size");
    }
    let transfers = svc.fleet.upgrade_transfers();
    if !transfers.is_active(&operation) {
        return endpoint.not_staging();
    }
    transfers.record_node_received(&operation, parsed.received);
    endpoint.count("204", "ok");
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use steve_node_api::testkit::FakeNode;

    const TARGET: &str = env!("STEVE_BUILD_TARGET");

    fn build(v: &str, c: char) -> BuildIdentity {
        BuildIdentity {
            version: v.into(),
            commit: c.to_string().repeat(40),
            target: TARGET.into(),
        }
    }

    // Fixed active link generation used by single-link upgrade unit test doubles.
    const TEST_LINK_GENERATION: u64 = 1;

    fn test_normal_snapshot(generation: Option<u64>) -> super::super::LinkSnapshot {
        super::super::LinkSnapshot {
            generation,
            link_mode: steve_types::devices::NodeLinkMode::Normal,
            protocol: generation.map(|_| PROTOCOL),
            protocol_older: None,
            link_failure: None,
        }
    }

    struct TestFleet {
        node: Arc<FakeNode>,
        remote: Mutex<Option<Arc<steve_node_wire::RemoteNode>>>,
        holds: Mutex<Vec<bool>>,
        protocol_older: Mutex<Option<steve_types::devices::NodeProtocolOlder>>,
    }

    impl Fleet for TestFleet {
        fn discovery(&self, _: &NodeId) -> Arc<dyn Discovery> {
            if let Some(remote) = self.remote.lock().unwrap().clone() {
                return remote;
            }
            self.node.clone()
        }
        fn link_snapshot(&self, _: &str) -> super::super::LinkSnapshot {
            let protocol_older_override = *self.protocol_older.lock().unwrap();
            let remote_upgrade = self
                .remote
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|r| r.is_upgrade());
            let protocol_older = protocol_older_override.or_else(|| {
                remote_upgrade.then_some(steve_types::devices::NodeProtocolOlder::Node)
            });
            let link_mode = if protocol_older.is_some() {
                steve_types::devices::NodeLinkMode::UpgradeOnly
            } else {
                steve_types::devices::NodeLinkMode::Normal
            };
            let protocol = match protocol_older {
                Some(steve_types::devices::NodeProtocolOlder::Node) => Some(PROTOCOL - 1),
                Some(steve_types::devices::NodeProtocolOlder::Hub) => Some(PROTOCOL + 1),
                None => Some(PROTOCOL),
            };
            super::super::LinkSnapshot {
                generation: Some(TEST_LINK_GENERATION),
                link_mode,
                protocol,
                protocol_older,
                link_failure: None,
            }
        }
        fn hold(&self, _: &str, on: bool) {
            self.holds.lock().unwrap().push(on);
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        store: Store,
        data: PathBuf,
        node: Arc<FakeNode>,
        fleet: Arc<TestFleet>,
        up: Arc<Upgrades>,
    }

    fn fixture(features: bool, hub: Option<BuildIdentity>, drain_ms: u64) -> Fixture {
        fixture_with_publisher(features, hub, drain_ms, steve_store::NoPublisher)
    }

    fn fixture_with_publisher(
        features: bool,
        hub: Option<BuildIdentity>,
        drain_ms: u64,
        publisher: impl steve_store::Publisher + 'static,
    ) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.sqlite3"), publisher).unwrap();
        store.ensure_workspace().unwrap();
        steve_store::testkit::hub::hub_fixtures::seed_nodes(&store).unwrap();
        let release = dir.path().join("release");
        std::fs::create_dir_all(release.join("bin")).unwrap();
        let h = hub.clone().unwrap_or_else(|| build("0.0.0", 'f'));
        std::fs::write(
            release.join("release.json"),
            json!({"format_version":1,"version":h.version,"commit":h.commit}).to_string(),
        )
        .unwrap();
        std::fs::write(release.join("bin/steve-node"), b"#!/bin/sh\n").unwrap();
        std::fs::write(release.join("bin/steve"), b"maintenance CLI fixture\n").unwrap();
        let node = FakeNode::new("n_a");
        if features {
            node.set_upgradable(true);
        }
        node.set_build(Some(build("1.0.0", 'a')));
        let fleet = Arc::new(TestFleet {
            node: node.clone(),
            remote: Mutex::new(None),
            holds: Mutex::new(vec![]),
            protocol_older: Mutex::new(None),
        });
        let timing = Timing {
            poll: Duration::from_millis(20),
            stage_stall: Duration::from_secs(5),
            drain: Duration::from_millis(drain_ms),
            health: Duration::from_secs(1),
            probe: BUILD_PROBE_TIMEOUT,
        };
        let data = dir.path().join("data");
        let up = Upgrades::with(
            store.clone(),
            data.clone(),
            fleet.clone(),
            timing,
            hub,
            Some(release),
        );
        Fixture {
            _dir: dir,
            store,
            data,
            node,
            fleet,
            up,
        }
    }

    async fn ended(f: &Fixture, op: &str) -> UpgradeRow {
        for _ in 0..500 {
            let r = f.up.row(op).await.unwrap();
            if UPGRADE_DONE.contains(&r.phase.as_str()) {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the upgrade did not end");
    }

    struct ArchiveServer {
        store: Store,
        data: PathBuf,
        reads: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl steve_node_wire::Handler for ArchiveServer {
        async fn handle(&self, _: &str, _: Value) -> ApiResult<Value> {
            panic!("upgrade-only orchestration must not call ordinary Hub ports")
        }
        async fn handle_upgrade(&self, method: &str, p: Value) -> upgrade_v1::Result<Value> {
            assert_eq!(method, upgrade_v1::UPGRADE_FETCH);
            let request = steve_node_wire::upgrade::decode(p)?;
            let (access, id, offset, max) = upgrade_bridge::fetch_request(request)?;
            let max = max.min(steve_node_wire::envelope::CHUNK_BYTES);
            let FileAccess::Operation { operation } = access else {
                panic!("execution scope in upgrade")
            };
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let chunk = read_chunk(
                &self.store,
                &self.data,
                &NodeId::new("n_a").unwrap(),
                &operation,
                &id,
                offset,
                max,
                None,
            )
            .map_err(upgrade_v1::Error::from)?;
            steve_node_wire::upgrade::encode(upgrade_v1::FetchResponse::from(chunk))
        }
    }

    struct FetchingNode {
        server: Arc<steve_node_wire::NodeServer<FakeNode>>,
        link: Arc<steve_node_wire::HubLink>,
        calls: Mutex<Vec<String>>,
        fetched: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl steve_node_wire::Handler for FetchingNode {
        async fn handle(&self, _: &str, _: Value) -> ApiResult<Value> {
            panic!("upgrade-only orchestration must not call ordinary Node ports")
        }
        async fn handle_upgrade(&self, method: &str, p: Value) -> upgrade_v1::Result<Value> {
            self.calls.lock().unwrap().push(method.into());
            if method == upgrade_v1::UPGRADE_STAGE {
                let request: upgrade_v1::StageRequest =
                    steve_node_wire::upgrade::decode(p.clone())?;
                let conn = self.link.current().ok_or_else(|| {
                    upgrade_v1::Error::from(steve_node_api::Error::later(
                        steve_node_api::Code::Unavailable,
                        "hub not connected",
                    ))
                })?;
                let mut bytes = vec![];
                loop {
                    let payload = steve_node_wire::upgrade::encode(upgrade_v1::FetchRequest {
                        operation: request.operation.clone(),
                        offset: bytes.len() as u64,
                        max: steve_node_wire::envelope::CHUNK_BYTES,
                    })?;
                    let raw = conn
                        .call_upgrade(upgrade_v1::UPGRADE_FETCH, payload, None)
                        .await
                        .map_err(upgrade_v1::Error::from)?;
                    let chunk: upgrade_v1::FetchResponse = steve_node_wire::upgrade::decode(raw)?;
                    assert_eq!(chunk.offset, bytes.len() as u64);
                    bytes.extend(chunk.bytes);
                    if chunk.eof {
                        break;
                    }
                }
                assert_eq!(bytes.len() as u64, request.size);
                assert_eq!(hex::encode(Sha256::digest(&bytes)), request.sha256);
                self.fetched
                    .store(bytes.len(), std::sync::atomic::Ordering::SeqCst);
            }
            steve_node_wire::Handler::handle_upgrade(&*self.server, method, p).await
        }
    }

    #[tokio::test]
    async fn the_upgrade_orchestrator_finishes_over_only_the_five_frozen_methods() {
        use steve_node_wire::{Conn, ConnOptions, HubLink, NodeServer, RemoteNode};
        let f = fixture(true, Some(build("2.0.0", 'b')), 1000);
        let (hub, peer) = steve_node_wire::testkit::pair();
        let archive = Arc::new(ArchiveServer {
            store: f.store.clone(),
            data: f.data.clone(),
            reads: std::sync::atomic::AtomicUsize::new(0),
        });
        let node = Arc::new(FetchingNode {
            server: NodeServer::new(f.node.clone()),
            link: HubLink::new(),
            calls: Mutex::new(vec![]),
            fetched: std::sync::atomic::AtomicUsize::new(0),
        });
        let options = |side| ConnOptions {
            side,
            mode: upgrade_v1::Mode::Upgrade,
            ..Default::default()
        };
        let hub_connection = Conn::spawn(hub.sink, hub.stream, 7, archive.clone(), options("h"));
        let node_connection = Conn::spawn(peer.sink, peer.stream, 7, node.clone(), options("n"));
        node.link.set(Some(node_connection.clone()));
        let remote = RemoteNode::new(NodeId::new("n_a").unwrap());
        remote.attach(hub_connection.clone(), false);
        *f.fleet.remote.lock().unwrap() = Some(remote);
        f.up.look("n_a").await.unwrap();
        let row = f
            .store
            .read(|db| store_nodes::get(db, "n_a"))
            .unwrap()
            .unwrap();
        let view = f.up.view(
            &row,
            "notify",
            None,
            None,
            &f.fleet.link_snapshot(&row.node_id),
            None,
        );
        assert_eq!(view["link_mode"], "upgrade_only");
        assert_eq!(view["protocol_older"], "node");
        assert_eq!(view["reason"], "outdated");
        assert_eq!(view["can"], true);
        let operation = f.up.start("n_a", "u", false).await.unwrap();
        let completed = ended(&f, &operation).await;
        assert_eq!(completed.phase, "succeeded", "{:?}", completed.error);
        assert!(archive.reads.load(std::sync::atomic::Ordering::SeqCst) > 0);
        assert_eq!(
            node.fetched.load(std::sync::atomic::Ordering::SeqCst) as i64,
            completed.size
        );
        for method in [
            upgrade_v1::PROBE_BUILD,
            upgrade_v1::UPGRADE_STAGE,
            upgrade_v1::UPGRADE_SWITCH,
            upgrade_v1::UPGRADE_STATUS,
        ] {
            assert!(
                node.calls.lock().unwrap().iter().any(|m| m == method),
                "{method}"
            );
        }
        node.link.set(None);
        node_connection.close(None, steve_node_wire::close::GOODBYE, "fixture ended");
        hub_connection.close(None, steve_node_wire::close::GOODBYE, "fixture ended");
    }

    /// Wire-level compatibility proof against frozen v0.9.0 (PROTOCOL=12) JSON frames:
    /// no shared peer Rust upgrade types are used to encode or decode the peer side.
    #[tokio::test]
    async fn v090_wire_peer_completes_handshake_look_stage_fetch_and_switch_in_upgrade_mode() {
        use futures::{SinkExt, StreamExt};
        use steve_node_wire::envelope::Frame;
        use steve_node_wire::handshake::{self, Admission, Admitted, Hello};
        use steve_node_wire::{Conn, ConnOptions, Identity, RemoteNode};

        const V090_PROTOCOL: u32 = 12;
        assert_ne!(V090_PROTOCOL, PROTOCOL);

        let f = fixture(true, Some(build("0.11.1", 'b')), 1000);
        let node_id_str = "n_a";
        let hub_id = "hub_v011";
        let node_identity = Identity::from_seed([9; 32]);
        let hub_identity = Identity::from_seed([3; 32]);

        struct StaticAdmit([u8; 32]);
        #[async_trait::async_trait]
        impl Admission for StaticAdmit {
            async fn key(&self, _: &NodeId) -> Result<Option<[u8; 32]>, String> {
                Ok(Some(self.0))
            }
            async fn admit(&self, _: &Hello) -> Result<Option<Admitted>, String> {
                Ok(Some(Admitted { generation: 7 }))
            }
        }

        let (mut hub_wire, mut peer_wire) = steve_node_wire::testkit::pair();
        let admit = StaticAdmit(node_identity.public());
        let hub_id_copy = hub_id.to_string();
        let hub_accept = tokio::spawn(async move {
            let (hello, admitted) = handshake::accept_as(
                &mut hub_wire.sink,
                &mut hub_wire.stream,
                &hub_id_copy,
                &admit,
                Some(&hub_identity),
                &[],
            )
            .await
            .expect("v0.11 Hub accepts v0.9.0 hello");
            (hub_wire, hello, admitted)
        });

        // 1. Frozen v0.9.0 handshake: receive Hub challenge, send raw v0.9.0 hello (proto=12), receive welcome.
        let Some(Ok(Frame::Text(challenge_raw))) = peer_wire.stream.next().await else {
            panic!("expected Hub challenge frame");
        };
        let challenge_json: Value = serde_json::from_str(&challenge_raw).unwrap();
        assert_eq!(challenge_json["v"], 1);
        assert_eq!(challenge_json["t"], "ctl");
        assert_eq!(challenge_json["m"], "challenge");
        let challenge_p = &challenge_json["p"];
        let nonce = challenge_p["nonce"].as_str().unwrap();
        let conn_id = challenge_p["conn_id"].as_str().unwrap();
        assert_eq!(challenge_p["hub_id"], hub_id);
        assert_eq!(challenge_p["upgrade_protocol"], 1);

        // Compute the frozen v0.9.0 Ed25519 signature over canonical unsigned hello JSON.
        let unsigned_hello = format!(
            r#"{{"node_id":"{node_id_str}","proto":{V090_PROTOCOL},"sig":"","upgrade_protocol":1}}"#
        );
        let mut sign_input = Vec::new();
        sign_input.extend_from_slice(b"steve-node-hello-v1");
        for binding in [hub_id, conn_id, nonce] {
            sign_input.push(0);
            sign_input.extend_from_slice(binding.as_bytes());
        }
        sign_input.push(0);
        sign_input.extend_from_slice(&Sha256::digest(unsigned_hello.as_bytes()));
        let sig_hex = hex::encode(node_identity.sign(&sign_input));

        let v090_hello_frame = format!(
            r#"{{"v":1,"t":"ctl","id":"hs_hello","m":"hello","gen":0,"p":{{"node_id":"{node_id_str}","proto":{V090_PROTOCOL},"upgrade_protocol":1,"sig":"{sig_hex}"}}}}"#
        );
        peer_wire
            .sink
            .send(Frame::Text(v090_hello_frame))
            .await
            .unwrap();

        let Some(Ok(Frame::Text(welcome_raw))) = peer_wire.stream.next().await else {
            panic!("expected Hub welcome frame");
        };
        let welcome_json: Value = serde_json::from_str(&welcome_raw).unwrap();
        assert_eq!(welcome_json["v"], 1);
        assert_eq!(welcome_json["t"], "ctl");
        assert_eq!(welcome_json["m"], "welcome");
        assert_eq!(welcome_json["p"]["gen"], 7);
        assert_eq!(welcome_json["p"]["proto"], PROTOCOL);

        let (hub_wire, hello, admitted) = hub_accept.await.unwrap();
        assert_eq!(hello.proto, V090_PROTOCOL);
        assert_eq!(admitted.generation, 7);
        let mode = upgrade_v1::Mode::between(PROTOCOL, hello.proto);
        assert_eq!(mode, upgrade_v1::Mode::Upgrade);

        let archive_server = Arc::new(ArchiveServer {
            store: f.store.clone(),
            data: f.data.clone(),
            reads: std::sync::atomic::AtomicUsize::new(0),
        });
        let hub_conn = Conn::spawn(
            hub_wire.sink,
            hub_wire.stream,
            admitted.generation,
            archive_server.clone(),
            ConnOptions {
                side: "h",
                mode,
                heartbeat: Duration::from_secs(600),
                dead_after: Duration::from_secs(600),
            },
        );
        let remote = RemoteNode::new(NodeId::new(node_id_str).unwrap());
        remote.attach(hub_conn.clone(), false);
        *f.fleet.remote.lock().unwrap() = Some(remote);

        // 2. Frozen v0.9.0 peer loop answering raw JSON frames for probe_build, upgrade_stage
        //    (including upgrade_fetch of the archive), upgrade_status, and upgrade_switch.
        let v090_commit = "a".repeat(40);
        let target_triple = TARGET.to_string();
        let peer_task = tokio::spawn(async move {
            let mut phase = String::new();
            let mut current_op = String::new();
            let mut target_version = String::new();
            let mut downloaded = Vec::new();
            let mut methods_seen = Vec::new();
            let mut switched = false;

            while let Some(Ok(frame)) = peer_wire.stream.next().await {
                let Frame::Text(text) = frame else { continue };
                let msg: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(
                    msg["v"], 1,
                    "v0.9.0 peer only expects upgrade v1 frames: {text}"
                );
                if msg["t"] != "req" {
                    continue;
                }
                let req_id = msg["id"].as_str().unwrap().to_string();
                let method = msg["m"].as_str().unwrap().to_string();
                methods_seen.push(method.clone());
                let resp_payload = match method.as_str() {
                    "probe_build" => {
                        assert_eq!(msg["p"], json!({}));
                        json!({
                            "ok": {
                                "build": {
                                    "version": "0.9.0",
                                    "commit": v090_commit,
                                    "target": target_triple,
                                },
                                "upgradable": true,
                                "running": 0
                            }
                        })
                    }
                    "upgrade_stage" => {
                        current_op = msg["p"]["operation"].as_str().unwrap().to_string();
                        target_version = msg["p"]["build"]["version"].as_str().unwrap().to_string();
                        let want_size = msg["p"]["size"].as_u64().unwrap();
                        let want_sha = msg["p"]["sha256"].as_str().unwrap().to_string();
                        assert!(msg["p"]["health_secs"].as_u64().unwrap() > 0);

                        // Fetch the offered archive using raw v0.9.0 upgrade_fetch JSON frames.
                        let mut offset = 0u64;
                        let mut fetch_seq = 0u32;
                        loop {
                            fetch_seq += 1;
                            let fetch_id = format!("n_fetch_{fetch_seq}");
                            let fetch_frame = json!({
                                "v": 1,
                                "t": "req",
                                "id": fetch_id,
                                "m": "upgrade_fetch",
                                "gen": 7,
                                "p": {
                                    "operation": current_op,
                                    "offset": offset,
                                    "max": 32768
                                }
                            });
                            peer_wire
                                .sink
                                .send(Frame::Text(fetch_frame.to_string()))
                                .await
                                .unwrap();
                            let Some(Ok(Frame::Text(chunk_raw))) = peer_wire.stream.next().await
                            else {
                                panic!("expected upgrade_fetch response");
                            };
                            let chunk_msg: Value = serde_json::from_str(&chunk_raw).unwrap();
                            assert_eq!(chunk_msg["v"], 1);
                            assert_eq!(chunk_msg["t"], "res");
                            assert_eq!(chunk_msg["re"], fetch_id);
                            let ok = &chunk_msg["p"]["ok"];
                            assert_eq!(ok["offset"].as_u64().unwrap(), offset);
                            let bytes = hex::decode(ok["bytes"].as_str().unwrap()).unwrap();
                            offset += bytes.len() as u64;
                            downloaded.extend_from_slice(&bytes);
                            if ok["eof"].as_bool().unwrap() {
                                break;
                            }
                        }
                        assert_eq!(downloaded.len() as u64, want_size);
                        assert_eq!(hex::encode(Sha256::digest(&downloaded)), want_sha);

                        // Verify the archive meets v0.9.0 ServiceUpgrader::verify expectations.
                        let mut archive =
                            tar::Archive::new(flate2::read::GzDecoder::new(downloaded.as_slice()));
                        let mut entries = std::collections::HashMap::new();
                        for entry in archive.entries().unwrap() {
                            let mut entry = entry.unwrap();
                            let path = entry.path().unwrap().to_string_lossy().into_owned();
                            let mut buf = Vec::new();
                            std::io::Read::read_to_end(&mut entry, &mut buf).unwrap();
                            entries.insert(path, buf);
                        }
                        let manifest: Value =
                            serde_json::from_slice(entries.get("release.json").unwrap()).unwrap();
                        assert_eq!(manifest["format_version"], 1);
                        assert_eq!(manifest["version"], target_version);
                        assert!(entries.contains_key("bin/steve-node"));
                        assert!(entries.contains_key("bin/steve"));

                        phase = "staged".into();
                        json!({
                            "ok": {
                                "operation": current_op,
                                "phase": "staging",
                                "version": target_version,
                                "previous": "0.9.0",
                                "error": null,
                                "updated": 100
                            }
                        })
                    }
                    "upgrade_switch" => {
                        assert_eq!(msg["p"]["operation"], current_op);
                        assert_eq!(msg["p"]["action"], "switch");
                        phase = "switching".into();
                        switched = true;
                        json!({
                            "ok": {
                                "operation": current_op,
                                "phase": "switching",
                                "version": target_version,
                                "previous": "0.9.0",
                                "error": null,
                                "updated": 200
                            }
                        })
                    }
                    "upgrade_status" => {
                        assert_eq!(msg["p"]["operation"], current_op);
                        if switched && phase == "switching" {
                            phase = "succeeded".into();
                        }
                        json!({
                            "ok": {
                                "operation": current_op,
                                "phase": phase,
                                "version": target_version,
                                "previous": "0.9.0",
                                "error": null,
                                "updated": 300
                            }
                        })
                    }
                    other => panic!("unexpected method sent to v0.9.0 peer: {other}"),
                };

                let response = json!({
                    "v": 1,
                    "t": "res",
                    "id": format!("n_res_{}", methods_seen.len()),
                    "re": req_id,
                    "gen": 7,
                    "p": resp_payload
                });
                peer_wire
                    .sink
                    .send(Frame::Text(response.to_string()))
                    .await
                    .unwrap();
                if phase == "succeeded" {
                    break;
                }
            }
            (methods_seen, downloaded.len())
        });

        // 3. Drive Hub Upgrades::look -> start -> switch end-to-end.
        let seen =
            f.up.look(node_id_str)
                .await
                .expect("look succeeds on v0.9.0");
        assert!(seen.upgradable);
        assert_eq!(seen.build.as_ref().unwrap().version, "0.9.0");

        let op =
            f.up.start(node_id_str, "u1", false)
                .await
                .expect("start succeeds on v0.9.0");
        let completed = ended(&f, &op).await;
        assert_eq!(completed.phase, "succeeded", "{:?}", completed.error);
        assert!(
            archive_server
                .reads
                .load(std::sync::atomic::Ordering::SeqCst)
                > 0
        );

        let (methods_seen, fetched_len) = peer_task.await.unwrap();
        assert_eq!(fetched_len as i64, completed.size);
        for required in [
            "probe_build",
            "upgrade_stage",
            "upgrade_status",
            "upgrade_switch",
        ] {
            assert!(
                methods_seen.iter().any(|m| m == required),
                "missing {required} in {methods_seen:?}"
            );
        }
        hub_conn.close(None, steve_node_wire::close::GOODBYE, "done");
    }

    #[tokio::test]
    async fn an_outdated_node_is_staged_drained_and_switched_to_the_hubs_own_build() {
        let upgrades = Arc::new(std::sync::OnceLock::<std::sync::Weak<Upgrades>>::new());
        let staged_bytes = Arc::new(Mutex::new(None::<Vec<u8>>));
        let (send, mut received) = tokio::sync::mpsc::unbounded_channel();
        let publisher = steve_store::FnPublisher({
            let upgrades = upgrades.clone();
            let staged_bytes = Arc::clone(&staged_bytes);
            move |_| {
                let Some(up) = upgrades.get().and_then(std::sync::Weak::upgrade) else {
                    return;
                };
                let latest = up
                    .store
                    .read(|c| store_nodes::upgrade_latest(c, "n_a"))
                    .unwrap();
                if let Some(row) = &latest
                    && row.phase == "staging"
                    && !row.file.is_empty()
                {
                    let mut guard = staged_bytes.lock().unwrap();
                    if guard.is_none() {
                        *guard =
                            Some(std::fs::read(&row.file).expect("live staging bundle exists"));
                    }
                }
                if latest.is_some_and(|row| row.phase == "succeeded") {
                    let _ = send.send(up.seen("n_a").and_then(|seen| seen.build));
                }
            }
        });
        let f = fixture_with_publisher(true, Some(build("2.0.0", 'b')), 1000, publisher);
        assert!(upgrades.set(Arc::downgrade(&f.up)).is_ok());
        let op = f.up.start("n_a", "u", false).await.unwrap();
        let r = ended(&f, &op).await;
        assert_eq!(r.phase, "succeeded", "{:?}", r.error);
        let build_at_commit = tokio::time::timeout(Duration::from_secs(1), received.recv())
            .await
            .expect("upgrade success was published")
            .expect("publication carried the observed build");
        assert_eq!(build_at_commit, Some(build("2.0.0", 'b')));
        assert_eq!(r.from_version.as_deref(), Some("1.0.0"));
        // what the node was asked to stage is the archive the hub kept while live, checksum and all
        let staged = f.node.staged_upgrades();
        assert_eq!(staged.len(), 1);
        let bytes = staged_bytes
            .lock()
            .unwrap()
            .clone()
            .expect("captured live staging bundle bytes");
        // After UpgradeFinished cleanup runs, the unreferenced bundle is reclaimed from disk.
        steve_runtime::testkit::eventually_sync("finished bundle is reclaimed", || {
            !Path::new(&r.file).exists()
        })
        .await;
        assert_eq!(staged[0].sha256, hex::encode(Sha256::digest(&bytes)));
        assert_eq!(staged[0].size, bytes.len() as u64);
        assert_eq!(staged[0].build, build("2.0.0", 'b'));
        // Both executables are covered by the offered checksum and the CLI promise.
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]));
        let mut names = vec![];
        for entry in archive.entries().unwrap() {
            use std::io::Read;
            let mut entry = entry.unwrap();
            let name = entry.path().unwrap().display().to_string();
            let mut data = vec![];
            entry.read_to_end(&mut data).unwrap();
            if name == "bin/steve" {
                assert_eq!(entry.header().mode().unwrap(), 0o755);
                assert_eq!(data, b"maintenance CLI fixture\n");
            }
            if name == "release.json" {
                let manifest: Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(manifest["cli_protocol"], 2);
            }
            names.push(name);
        }
        names.sort();
        assert_eq!(names, vec!["bin/steve", "bin/steve-node", "release.json"]);
        // new turns held only while it switched
        assert_eq!(*f.fleet.holds.lock().unwrap(), vec![true, false]);
        assert_eq!(f.up.seen("n_a").unwrap().build, Some(build("2.0.0", 'b')));
        // done: now current, nothing more to do
        assert_eq!(
            f.up.start("n_a", "u", false).await.unwrap_err(),
            UpgradeStartError::Current
        );
    }

    #[tokio::test]
    async fn a_hub_without_its_cli_uses_the_verified_installer_or_fails_before_staging() {
        let f = fixture(true, Some(build("2.0.0", 'b')), 1000);
        let release = f.up.release_dir.clone();
        // A complete local release does not even poll the download future.
        upgrade_archive(&build("2.0.0", 'b'), release.clone(), async {
            panic!("complete local release must not download an installer")
        })
        .await
        .unwrap();
        std::fs::remove_file(release.as_ref().unwrap().join("bin/steve")).unwrap();
        let checked = b"verified installer fixture";
        assert_eq!(
            upgrade_archive(&build("2.0.0", 'b'), release.clone(), async {
                Ok(checked.to_vec())
            })
            .await
            .unwrap(),
            checked
        );
        let error = upgrade_archive(&build("2.0.0", 'b'), release, async {
            anyhow::bail!("installer is unavailable")
        })
        .await
        .unwrap_err();
        let why = format!("{error:#}");
        assert!(
            why.contains("verified installer") && why.contains("STEVE_NODE_INSTALLERS"),
            "{why}"
        );
        assert!(f.node.staged_upgrades().is_empty());
        assert!(f.fleet.holds.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_switch_the_node_rolled_back_is_reported_as_such() {
        let f = fixture(true, Some(build("2.0.0", 'b')), 1000);
        f.node
            .set_upgrade_outcome("rolled_back", Some("the new release did not link"));
        let op = f.up.start("n_a", "u", false).await.unwrap();
        let r = ended(&f, &op).await;
        assert_eq!(r.phase, "rolled_back");
        assert!(r.error.unwrap().contains("did not link"));
        assert_eq!(f.up.seen("n_a").unwrap().build, Some(build("1.0.0", 'a')));
    }

    #[tokio::test]
    async fn running_turns_past_the_drain_time_give_it_up_unless_forced() {
        for force in [false, true] {
            let f = fixture(true, Some(build("2.0.0", 'b')), 100);
            steve_store::testkit::hub::hub_fixtures::seed_node_commands(&f.store).unwrap();
            let op = f.up.start("n_a", "u", force).await.unwrap();
            let r = ended(&f, &op).await;
            if force {
                assert_eq!(r.phase, "succeeded");
            } else {
                assert_eq!(r.phase, "failed");
                assert!(r.error.unwrap().contains("still ran"));
                let s = f
                    .node
                    .upgrade_status(OperationId::new(op.clone()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(s.phase, "abandoned", "the staged release is given up");
            }
            assert_eq!(f.fleet.holds.lock().unwrap().last(), Some(&false));
        }
    }

    #[tokio::test]
    async fn switch_now_ends_the_wait_at_once_and_never_starts_another_upgrade() {
        // a drain time far longer than the test: only "switch now" can end the wait
        let f = fixture(true, Some(build("2.0.0", 'b')), 600_000);
        assert_eq!(
            f.up.switch_now("n_a").await.unwrap_err(),
            "not_upgrading",
            "nothing under way: nothing to switch, nothing started"
        );
        assert!(f.node.staged_upgrades().is_empty());
        steve_store::testkit::hub::hub_fixtures::seed_node_commands(&f.store).unwrap();
        let op = f.up.start("n_a", "u", false).await.unwrap();
        // waiting for the running turn
        for _ in 0..500 {
            if f.up.row(&op).await.unwrap().phase == "draining" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(f.up.row(&op).await.unwrap().phase, "draining");
        // a second start is still refused; switch now acts on the same upgrade
        assert_eq!(
            f.up.start("n_a", "u", true).await.unwrap_err(),
            UpgradeStartError::Busy
        );
        assert_eq!(f.up.switch_now("n_a").await.unwrap(), op);
        let r = tokio::time::timeout(Duration::from_secs(5), ended(&f, &op))
            .await
            .expect("switch now did not wait out the drain time");
        assert_eq!(r.phase, "succeeded", "{:?}", r.error);
        assert!(r.force, "the record says it was forced");
        assert_eq!(f.node.staged_upgrades().len(), 1, "one upgrade, not two");
        assert_eq!(f.fleet.holds.lock().unwrap().last(), Some(&false));
        assert_eq!(f.up.switch_now("n_a").await.unwrap_err(), "not_upgrading");
    }

    #[tokio::test]
    async fn devices_keep_the_upgrade_assessment_when_the_hub_is_older() {
        let f = fixture(true, Some(build("2.0.0", 'b')), 1000);
        f.node.set_build(Some(build("3.0.0", 'c')));
        *f.fleet.protocol_older.lock().unwrap() =
            Some(steve_types::devices::NodeProtocolOlder::Hub);
        f.up.look("n_a").await.unwrap();
        let row = f
            .store
            .read(|db| store_nodes::get(db, "n_a"))
            .unwrap()
            .unwrap();
        let view = f.up.view(
            &row,
            "notify",
            None,
            None,
            &f.fleet.link_snapshot(&row.node_id),
            None,
        );
        assert_eq!(view["reason"], "manual");
        assert_eq!(view["can"], false);
        assert_eq!(view["link_mode"], "upgrade_only");
        assert_eq!(view["protocol_older"], "hub");
        assert_eq!(
            f.up.start("n_a", "u", true).await.unwrap_err(),
            UpgradeStartError::Manual
        );
        assert!(f.node.staged_upgrades().is_empty());
    }

    #[tokio::test]
    async fn only_a_node_that_says_so_and_runs_another_build_is_upgraded() {
        let manual = fixture(false, Some(build("2.0.0", 'b')), 1000);
        assert_eq!(
            manual.up.start("n_a", "u", false).await.unwrap_err(),
            UpgradeStartError::Manual
        );
        let dev = fixture(true, None, 1000);
        assert_eq!(
            dev.up.start("n_a", "u", false).await.unwrap_err(),
            UpgradeStartError::HubDevBuild
        );
        let current = fixture(true, Some(build("1.0.0", 'a')), 1000);
        assert_eq!(
            current.up.start("n_a", "u", false).await.unwrap_err(),
            UpgradeStartError::Current
        );
        // same version, another commit: still another build
        let rebuilt = fixture(true, Some(build("1.0.0", 'c')), 1000);
        assert!(rebuilt.up.start("n_a", "u", false).await.is_ok());
    }

    #[tokio::test]
    async fn the_auto_policy_upgrades_once_and_does_not_retry_a_failure() {
        let f = fixture(true, Some(build("2.0.0", 'b')), 1000);
        // notify (the default): nothing happens on its own
        f.up.sweep().await;
        assert!(f.node.staged_upgrades().is_empty());
        f.store
            .write(|tx| store_nodes::set_upgrade_default(tx, "auto", 1))
            .unwrap();
        f.node.set_upgrade_outcome("rolled_back", Some("no link"));
        f.up.sweep().await;
        let first = f
            .store
            .read(|c| store_nodes::upgrade_latest(c, "n_a"))
            .unwrap()
            .unwrap();
        ended(&f, &first.operation_id).await;
        f.up.sweep().await;
        assert_eq!(
            f.node.staged_upgrades().len(),
            1,
            "a failed version is not retried"
        );
        // a node's own policy wins over the hub's
        f.store
            .write(|tx| store_nodes::set_upgrade_policy(tx, "n_a", "u", Some("off")))
            .unwrap();
        let row = f
            .store
            .read(|c| store_nodes::get(c, "n_a"))
            .unwrap()
            .unwrap();
        assert_eq!(row.upgrade_policy.as_deref(), Some("off"));
        assert!(
            !f.store
                .write(|tx| store_nodes::set_upgrade_policy(tx, "n_a", "u", Some("always")))
                .unwrap()
        );
    }

    #[tokio::test]
    async fn the_archive_is_read_only_by_its_node_under_its_operation_while_it_stages() {
        let f = fixture(true, Some(build("2.0.0", 'b')), 1000);
        let dir = f.data.join("node-upgrades");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.tar.gz");
        std::fs::write(&file, b"0123456789").unwrap();
        let row = UpgradeRow {
            operation_id: "nup_x".into(),
            node_id: "n_a".into(),
            version: "2.0.0".into(),
            commit_sha: "b".repeat(40),
            target: TARGET.into(),
            from_version: None,
            artifact: format!("{ARTIFACT_PREFIX}nup_x"),
            file: file.display().to_string(),
            sha256: String::new(),
            size: 10,
            requested_by: "u".into(),
            force: false,
            phase: "staging".into(),
            cancelled_from: None,
            error: None,
            failure: None,
            created: 1,
            updated: 1,
        };
        f.store
            .write(|tx| store_nodes::upgrade_insert(tx, &row))
            .unwrap();
        let (n, op, id) = (
            NodeId::new("n_a").unwrap(),
            OperationId::new("nup_x").unwrap(),
            ArtifactId::new(row.artifact.clone()).unwrap(),
        );
        let c = read_chunk(&f.store, &f.data, &n, &op, &id, 4, 4, None).unwrap();
        assert_eq!((c.bytes.as_slice(), c.eof), (&b"4567"[..], false));
        let other = NodeId::new("n_b").unwrap();
        assert_eq!(
            read_chunk(&f.store, &f.data, &other, &op, &id, 0, 4, None)
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        let wrong_op = OperationId::new("nup_y").unwrap();
        assert!(read_chunk(&f.store, &f.data, &n, &wrong_op, &id, 0, 4, None).is_err());
        f.store
            .write(|tx| store_nodes::upgrade_phase(tx, "nup_x", "staged", None, None, 2))
            .unwrap();
        assert_eq!(
            read_chunk(&f.store, &f.data, &n, &op, &id, 0, 4, None)
                .unwrap_err()
                .code,
            Code::Forbidden,
            "not after it staged"
        );
    }

    #[tokio::test]
    async fn look_reconciles_stale_failed_upgrade_record_only_when_target_build_matches() {
        let f = fixture(true, Some(build("0.11.1", 'b')), 1000);
        // Seed a stale failed 0.6.0 -> 0.9.0@a record.
        let stale_row = UpgradeRow {
            operation_id: "nup_stale_090".into(),
            node_id: "n_a".into(),
            version: "0.9.0".into(),
            commit_sha: "a".repeat(40),
            target: TARGET.into(),
            from_version: Some("0.6.0".into()),
            artifact: format!("{ARTIFACT_PREFIX}nup_stale_090"),
            file: String::new(),
            sha256: String::new(),
            size: 0,
            requested_by: "u".into(),
            force: false,
            phase: "failed".into(),
            cancelled_from: None,
            error: Some("the hub restarted during the upgrade".into()),
            failure: None,
            created: 100,
            updated: 200,
        };
        f.store
            .write(|tx| store_nodes::upgrade_insert(tx, &stale_row))
            .unwrap();

        // Same version with a DIFFERENT commit must NOT falsely reconcile to succeeded.
        f.fleet.node.set_build(Some(build("0.9.0", 'c')));
        let _ = f.up.look("n_a").await.expect("probe succeeds");
        let latest = f
            .store
            .read(|c| store_nodes::upgrade_latest(c, "n_a"))
            .unwrap()
            .unwrap();
        assert_eq!(latest.phase, "failed");
        assert_eq!(
            latest.error.as_deref(),
            Some("the hub restarted during the upgrade")
        );

        // Same version with a blank commit must NOT reconcile a committed target row (fail closed).
        f.fleet.node.set_build(Some(BuildIdentity {
            version: "0.9.0".into(),
            commit: String::new(),
            target: TARGET.into(),
        }));
        let _ = f.up.look("n_a").await.expect("probe succeeds");
        let latest = f
            .store
            .read(|c| store_nodes::upgrade_latest(c, "n_a"))
            .unwrap()
            .unwrap();
        assert_eq!(latest.phase, "failed");

        // Reporting the exact target build (version + commit) reconciles to succeeded.
        f.fleet.node.set_build(Some(build("0.9.0", 'a')));
        let seen = f.up.look("n_a").await.expect("probe succeeds");
        assert_eq!(seen.build, Some(build("0.9.0", 'a')));
        let latest = f
            .store
            .read(|c| store_nodes::upgrade_latest(c, "n_a"))
            .unwrap()
            .unwrap();
        assert_eq!(latest.phase, "succeeded");
        assert_eq!(latest.error, None);

        // A failed record targeting a DIFFERENT version (0.10.0) must NOT be falsely reconciled
        // when the Node still reports 0.9.0.
        let other_row = UpgradeRow {
            operation_id: "nup_failed_010".into(),
            node_id: "n_a".into(),
            version: "0.10.0".into(),
            commit_sha: "d".repeat(40),
            target: TARGET.into(),
            from_version: Some("0.9.0".into()),
            artifact: format!("{ARTIFACT_PREFIX}nup_failed_010"),
            file: String::new(),
            sha256: String::new(),
            size: 0,
            requested_by: "u".into(),
            force: false,
            phase: "failed".into(),
            cancelled_from: None,
            error: Some("switch timed out".into()),
            failure: None,
            created: 300,
            updated: 400,
        };
        f.store
            .write(|tx| store_nodes::upgrade_insert(tx, &other_row))
            .unwrap();
        let _ = f.up.look("n_a").await.expect("probe succeeds");
        let latest = f
            .store
            .read(|c| store_nodes::upgrade_latest(c, "n_a"))
            .unwrap()
            .unwrap();
        assert_eq!(latest.operation_id, "nup_failed_010");
        assert_eq!(latest.phase, "failed");
        assert_eq!(latest.error.as_deref(), Some("switch timed out"));

        // A commit-less (dev/legacy) record retains version-only reconciliation behavior.
        let legacy_row = UpgradeRow {
            operation_id: "nup_legacy_090".into(),
            node_id: "n_a".into(),
            version: "0.9.0".into(),
            commit_sha: String::new(),
            target: TARGET.into(),
            from_version: Some("0.8.0".into()),
            artifact: format!("{ARTIFACT_PREFIX}nup_legacy_090"),
            file: String::new(),
            sha256: String::new(),
            size: 0,
            requested_by: "u".into(),
            force: false,
            phase: "failed".into(),
            cancelled_from: None,
            error: Some("legacy timeout".into()),
            failure: None,
            created: 500,
            updated: 600,
        };
        f.store
            .write(|tx| store_nodes::upgrade_insert(tx, &legacy_row))
            .unwrap();
        f.fleet.node.set_build(Some(build("0.9.0", 'c')));
        let _ = f.up.look("n_a").await.expect("probe succeeds");
        let latest = f
            .store
            .read(|c| store_nodes::upgrade_latest(c, "n_a"))
            .unwrap()
            .unwrap();
        assert_eq!(latest.operation_id, "nup_legacy_090");
        assert_eq!(latest.phase, "succeeded");
        assert_eq!(latest.error, None);
    }

    #[tokio::test]
    async fn build_probe_failure_marks_view_stale_and_preserves_last_known_build() {
        let f = fixture(true, Some(build("2.0.0", 'b')), 100);
        let first = f.up.look("n_a").await.expect("initial build probe");
        let node_row = f
            .store
            .read(|c| store_nodes::list_live(c))
            .unwrap()
            .into_iter()
            .find(|n| n.node_id == "n_a")
            .expect("node row");
        let fresh_view = f.up.view(
            &node_row,
            "manual",
            None,
            None,
            &f.fleet.link_snapshot(&node_row.node_id),
            None,
        );
        assert_eq!(fresh_view["stale"], false);
        assert_eq!(fresh_view["checked_at"], first.at);
        assert_eq!(fresh_view["build"]["version"], "1.0.0");

        // Next build probe fails over a lost remote link; view keeps last-known build and
        // `checked_at` while flagging `stale: true`.
        let detached = steve_node_wire::RemoteNode::new(NodeId::new("n_a").unwrap());
        *f.fleet.remote.lock().unwrap() = Some(detached);
        assert!(f.up.look("n_a").await.is_none());
        let stale_view = f.up.view(
            &node_row,
            "manual",
            None,
            None,
            &f.fleet.link_snapshot(&node_row.node_id),
            None,
        );
        assert_eq!(stale_view["stale"], true);
        assert_eq!(stale_view["checked_at"], first.at);
        assert_eq!(stale_view["build"]["version"], "1.0.0");

        // Recovery clears the stale flag.
        *f.fleet.remote.lock().unwrap() = None;
        let recovered = f.up.look("n_a").await.expect("recovered build probe");
        let recovered_view = f.up.view(
            &node_row,
            "manual",
            None,
            None,
            &f.fleet.link_snapshot(&node_row.node_id),
            None,
        );
        assert_eq!(recovered_view["stale"], false);
        assert_eq!(recovered_view["checked_at"], recovered.at);
    }

    #[tokio::test]
    async fn reconnect_generation_preempts_in_flight_look_and_fences_late_old_error() {
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
        use tokio::sync::{Notify, oneshot};

        struct GatedDiscovery {
            base: Arc<FakeNode>,
            generation: Arc<AtomicU64>,
            gated_gen: Arc<AtomicU64>,
            entered: Arc<Notify>,
            gate_rx: Mutex<Option<oneshot::Receiver<ApiResult<upgrade_v1::ProbeBuildResponse>>>>,
            done: Arc<Notify>,
            calls: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl Discovery for GatedDiscovery {
            async fn history(&self, page: PageRequest) -> ApiResult<Page<HistoryEntry>> {
                self.base.history(page).await
            }
            async fn import_history(&self, c: Command<HistoryImport>) -> ApiResult<Receipt> {
                self.base.import_history(c).await
            }
            async fn import_page(
                &self,
                import: OperationId,
                page: PageRequest,
            ) -> ApiResult<ImportedPage> {
                self.base.import_page(import, page).await
            }
            async fn locate(&self, source: HistoryRef) -> ApiResult<HistoryLocation> {
                self.base.locate(source).await
            }
            async fn set_session_capacity(&self, sessions: u32) -> ApiResult<()> {
                self.base.set_session_capacity(sessions).await
            }
            async fn probe(&self, fresh: bool) -> ApiResult<Capabilities> {
                self.base.probe(fresh).await
            }
            async fn probe_build(&self) -> ApiResult<upgrade_v1::ProbeBuildResponse> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let cur = self.generation.load(Ordering::SeqCst);
                let rx = if cur == self.gated_gen.load(Ordering::SeqCst) {
                    self.gate_rx.lock().unwrap().take()
                } else {
                    None
                };
                if let Some(rx) = rx {
                    self.entered.notify_one();
                    let res = rx.await.expect("gate sender dropped");
                    self.done.notify_one();
                    return res;
                }
                self.base.probe_build().await
            }
        }

        struct GenFleet {
            discovery: Arc<GatedDiscovery>,
            generation: Arc<AtomicU64>,
        }

        impl Fleet for GenFleet {
            fn discovery(&self, _: &NodeId) -> Arc<dyn Discovery> {
                self.discovery.clone()
            }
            fn link_snapshot(&self, _: &str) -> super::super::LinkSnapshot {
                let g = self.generation.load(Ordering::SeqCst);
                test_normal_snapshot((g > 0).then_some(g))
            }
            fn hold(&self, _: &str, _: bool) {}
        }

        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        steve_store::testkit::hub::hub_fixtures::seed_nodes(&store).unwrap();
        let node_row = store
            .read(|c| store_nodes::list_live(c))
            .unwrap()
            .into_iter()
            .find(|n| n.node_id == "n_a")
            .expect("node row");

        let base = FakeNode::new("n_a");
        base.set_upgradable(true);
        base.set_build(Some(build("1.0.0", 'a')));

        let generation = Arc::new(AtomicU64::new(1));
        let gated_gen = Arc::new(AtomicU64::new(0));
        let entered = Arc::new(Notify::new());
        let done = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let discovery = Arc::new(GatedDiscovery {
            base: base.clone(),
            generation: generation.clone(),
            gated_gen: gated_gen.clone(),
            entered: entered.clone(),
            gate_rx: Mutex::new(None),
            done: done.clone(),
            calls: calls.clone(),
        });
        let fleet = Arc::new(GenFleet {
            discovery: discovery.clone(),
            generation: generation.clone(),
        });
        let up = Upgrades::with(
            store.clone(),
            dir.path().to_path_buf(),
            fleet,
            Timing::from_vars(|_| None),
            Some(build("3.0.0", 'z')),
            None,
        );

        // Seed initial gen-1 observation.
        let initial = up.look("n_a").await.expect("initial gen-1 look");
        assert_eq!(
            initial.build.as_ref().map(|b| b.version.as_str()),
            Some("1.0.0")
        );

        // Block a gen-1 background `spawn_look_if_idle` in flight.
        let (tx1, rx1) = oneshot::channel();
        *discovery.gate_rx.lock().unwrap() = Some(rx1);
        gated_gen.store(1, Ordering::SeqCst);
        let calls_before = calls.load(Ordering::SeqCst);
        up.spawn_look_if_idle(store.clone(), "n_a".into());
        entered.notified().await;
        // A duplicate same-generation ask must still be deduplicated.
        up.spawn_look_if_idle(store.clone(), "n_a".into());
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst) - calls_before, 1);

        // Node reconnects to generation 2 while gen-1 probe is still blocked in flight.
        base.set_build(Some(build("2.0.0", 'b')));
        generation.store(2, Ordering::SeqCst);
        up.spawn_look_if_idle(store.clone(), "n_a".into());

        // Gen-2 must NOT be swallowed by gen-1's `in_flight` slot and must publish 2.0.0 cleanly.
        steve_runtime::testkit::eventually_sync("gen-2 build observed", || {
            up.seen("n_a")
                .and_then(|s| s.build)
                .is_some_and(|b| b.version == "2.0.0")
        })
        .await;
        let view_gen2 = up.view(
            &node_row,
            "manual",
            None,
            None,
            &up.fleet.link_snapshot(&node_row.node_id),
            None,
        );
        assert_eq!(view_gen2["stale"], false);
        assert_eq!(view_gen2["build"]["version"], "2.0.0");

        // Now gen-1 wakes up late with `Err(link lost)`: must be fenced and must NOT mark gen-2 stale.
        tx1.send(Err(Error::new(Code::Unavailable, "link lost")))
            .unwrap();
        done.notified().await;
        tokio::task::yield_now().await;
        let view_after_late_err = up.view(
            &node_row,
            "manual",
            None,
            None,
            &up.fleet.link_snapshot(&node_row.node_id),
            None,
        );
        assert_eq!(view_after_late_err["stale"], false);
        assert_eq!(view_after_late_err["build"]["version"], "2.0.0");

        // Also fence a late gen-2 `Ok(old_build)` arriving after gen-3 already observed 3.0.0.
        let (tx2, rx2) = oneshot::channel();
        *discovery.gate_rx.lock().unwrap() = Some(rx2);
        gated_gen.store(2, Ordering::SeqCst);
        up.spawn_look_if_idle(store.clone(), "n_a".into());
        entered.notified().await;

        base.set_build(Some(build("3.0.0", 'c')));
        generation.store(3, Ordering::SeqCst);
        up.spawn_look_if_idle(store.clone(), "n_a".into());
        steve_runtime::testkit::eventually_sync("gen-3 build observed", || {
            up.seen("n_a")
                .and_then(|s| s.build)
                .is_some_and(|b| b.version == "3.0.0")
        })
        .await;

        tx2.send(Ok(upgrade_v1::ProbeBuildResponse {
            build: Some(build("1.5.0", 'x').into()),
            upgradable: true,
            running: 0,
        }))
        .unwrap();
        done.notified().await;
        tokio::task::yield_now().await;
        let view_after_late_ok = up.view(
            &node_row,
            "manual",
            None,
            None,
            &up.fleet.link_snapshot(&node_row.node_id),
            None,
        );
        assert_eq!(view_after_late_ok["stale"], false);
        assert_eq!(view_after_late_ok["build"]["version"], "3.0.0");
    }

    #[tokio::test]
    async fn view_marks_prior_generation_seen_stale_and_unknown_until_reprobed() {
        use steve_types::devices::{NodeLinkMode, NodeProtocolOlder};

        struct SnapshotFleet {
            node: Arc<FakeNode>,
            snap: Mutex<super::super::LinkSnapshot>,
        }

        impl Fleet for SnapshotFleet {
            fn discovery(&self, _: &NodeId) -> Arc<dyn Discovery> {
                self.node.clone()
            }
            fn link_snapshot(&self, _: &str) -> super::super::LinkSnapshot {
                self.snap.lock().unwrap().clone()
            }
            fn hold(&self, _: &str, _: bool) {}
        }

        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        steve_store::testkit::hub::hub_fixtures::seed_nodes(&store).unwrap();
        let node_row = store
            .read(|c| store_nodes::list_live(c))
            .unwrap()
            .into_iter()
            .find(|n| n.node_id == "n_a")
            .expect("node row");

        let base = FakeNode::new("n_a");
        base.set_upgradable(true);
        base.set_build(Some(build("0.29.0", 'a')));

        let fleet = Arc::new(SnapshotFleet {
            node: base.clone(),
            snap: Mutex::new(super::super::LinkSnapshot {
                generation: Some(1),
                link_mode: NodeLinkMode::UpgradeOnly,
                protocol: Some(PROTOCOL - 1),
                protocol_older: Some(NodeProtocolOlder::Node),
                link_failure: None,
            }),
        });
        let up = Upgrades::with(
            store,
            dir.path().to_path_buf(),
            fleet.clone(),
            Timing::from_vars(|_| None),
            Some(build("2.0.0", 'b')),
            None,
        );

        let s1 = up.look("n_a").await.expect("gen-1 probe");
        assert_eq!(s1.generation, 1);
        let v1 = up.view(
            &node_row,
            "manual",
            None,
            None,
            &fleet.link_snapshot(&node_row.node_id),
            None,
        );
        assert_eq!(v1["stale"], false);
        assert_eq!(v1["can"], true);
        assert_eq!(v1["reason"], "outdated");
        assert_eq!(v1["link_mode"], "upgrade_only");
        assert_eq!(v1["build"]["version"], "0.29.0");

        // Node upgrades locally and reconnects on generation 2 (normal mode) before gen-2 probe returns.
        *fleet.snap.lock().unwrap() = super::super::LinkSnapshot {
            generation: Some(2),
            link_mode: NodeLinkMode::Normal,
            protocol: Some(PROTOCOL),
            protocol_older: None,
            link_failure: None,
        };
        assert!(up.seen_for_generation("n_a", 2).is_none());
        let v2 = up.view(
            &node_row,
            "manual",
            None,
            None,
            &fleet.link_snapshot(&node_row.node_id),
            None,
        );
        assert_eq!(v2["link_mode"], "normal");
        assert!(v2["protocol_older"].is_null());
        assert_eq!(v2["stale"], true);
        assert_eq!(v2["can"], false);
        assert_eq!(v2["reason"], "unknown");
        assert_eq!(v2["build"]["version"], "0.29.0");
        assert_eq!(v2["checked_at"], s1.at);

        base.set_build(Some(build("2.0.0", 'b')));
        let s2 = up.look("n_a").await.expect("gen-2 probe");
        assert_eq!(s2.generation, 2);
        let v2_after = up.view(
            &node_row,
            "manual",
            None,
            None,
            &fleet.link_snapshot(&node_row.node_id),
            None,
        );
        assert_eq!(v2_after["stale"], false);
        assert_eq!(v2_after["can"], false);
        assert_eq!(v2_after["reason"], "current");
        assert_eq!(v2_after["build"]["version"], "2.0.0");
        assert_eq!(v2_after["checked_at"], s2.at);
    }

    #[tokio::test]
    async fn auto_sweep_upgrades_same_version_new_commit_and_skips_failed_same_build() {
        let seed_row =
            |op: &str, ver: &str, commit: &str, from: &str, phase: &str, ts: i64| UpgradeRow {
                operation_id: op.into(),
                node_id: "n_a".into(),
                version: ver.into(),
                commit_sha: commit.into(),
                target: TARGET.into(),
                from_version: Some(from.into()),
                artifact: format!("{ARTIFACT_PREFIX}{op}"),
                file: String::new(),
                sha256: String::new(),
                size: 0,
                requested_by: NODE_UPGRADE_REQUESTER_HUB.into(),
                force: false,
                phase: phase.into(),
                cancelled_from: None,
                error: (phase != "succeeded").then(|| "prior failure".into()),
                failure: None,
                created: ts,
                updated: ts,
            };

        // 1. Same version + new commit after a prior succeeded upgrade to 0.25.0@a -> starts once.
        let f = fixture(true, Some(build("0.25.0", 'b')), 1000);
        f.node.set_build(Some(build("0.25.0", 'a')));
        f.store
            .write(|tx| {
                store_nodes::set_upgrade_default(tx, "auto", 1)?;
                store_nodes::upgrade_insert(
                    tx,
                    &seed_row(
                        "nup_prev_a",
                        "0.25.0",
                        &"a".repeat(40),
                        "0.24.0",
                        "succeeded",
                        10,
                    ),
                )?;
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();
        f.up.sweep().await;
        let latest = f
            .store
            .read(|c| store_nodes::upgrade_latest(c, "n_a"))
            .unwrap()
            .unwrap();
        assert_ne!(latest.operation_id, "nup_prev_a");
        assert_eq!(latest.version, "0.25.0");
        assert_eq!(latest.commit_sha, "b".repeat(40));
        let done = ended(&f, &latest.operation_id).await;
        assert_eq!(done.phase, "succeeded", "{:?}", done.error);
        assert_eq!(done.from_version.as_deref(), Some("0.25.0"));
        assert_eq!(f.up.seen("n_a").unwrap().build, Some(build("0.25.0", 'b')));
        assert_eq!(f.node.staged_upgrades().len(), 1);
        // Subsequent sweep does not re-run.
        f.up.sweep().await;
        assert_eq!(f.node.staged_upgrades().len(), 1);

        // 2. Failed same-version build stays rolled_back (not falsely reconciled on old commit)
        //    and is not retried automatically.
        let f_fail = fixture(true, Some(build("0.25.0", 'c')), 1000);
        f_fail.node.set_build(Some(build("0.25.0", 'b')));
        f_fail
            .node
            .set_upgrade_outcome("rolled_back", Some("new commit did not link"));
        f_fail
            .store
            .write(|tx| {
                store_nodes::set_upgrade_default(tx, "auto", 1)?;
                store_nodes::upgrade_insert(
                    tx,
                    &seed_row(
                        "nup_prev_b",
                        "0.25.0",
                        &"b".repeat(40),
                        "0.25.0",
                        "succeeded",
                        10,
                    ),
                )?;
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();
        f_fail.up.sweep().await;
        let attempt = f_fail
            .store
            .read(|c| store_nodes::upgrade_latest(c, "n_a"))
            .unwrap()
            .unwrap();
        assert_ne!(attempt.operation_id, "nup_prev_b");
        let failed = ended(&f_fail, &attempt.operation_id).await;
        assert_eq!(failed.phase, "rolled_back");
        assert_eq!(f_fail.node.staged_upgrades().len(), 1);
        // Next sweep runs look() -> reconcile_observed() while Node is still on 0.25.0@b.
        f_fail.up.sweep().await;
        let after_retry_sweep = f_fail
            .store
            .read(|c| store_nodes::upgrade_latest(c, "n_a"))
            .unwrap()
            .unwrap();
        assert_eq!(after_retry_sweep.operation_id, attempt.operation_id);
        assert_eq!(
            after_retry_sweep.phase, "rolled_back",
            "old commit of the same version must not reconcile a failed target build to succeeded"
        );
        assert_eq!(
            f_fail.node.staged_upgrades().len(),
            1,
            "failed same-version build must not be retried automatically"
        );

        // 2b. A prior `failed` same-version attempt on @c blocks retrying @c,
        //     but does NOT block upgrading to a newer same-version commit @d.
        let f_after_fail_same = fixture(true, Some(build("0.25.0", 'c')), 1000);
        f_after_fail_same.node.set_build(Some(build("0.25.0", 'b')));
        f_after_fail_same
            .store
            .write(|tx| {
                store_nodes::set_upgrade_default(tx, "auto", 1)?;
                store_nodes::upgrade_insert(
                    tx,
                    &seed_row(
                        "nup_failed_c",
                        "0.25.0",
                        &"c".repeat(40),
                        "0.25.0",
                        "failed",
                        10,
                    ),
                )?;
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();
        f_after_fail_same.up.sweep().await;
        assert!(f_after_fail_same.node.staged_upgrades().is_empty());

        let f_after_fail_new = fixture(true, Some(build("0.25.0", 'd')), 1000);
        f_after_fail_new.node.set_build(Some(build("0.25.0", 'b')));
        f_after_fail_new
            .store
            .write(|tx| {
                store_nodes::set_upgrade_default(tx, "auto", 1)?;
                store_nodes::upgrade_insert(
                    tx,
                    &seed_row(
                        "nup_failed_c",
                        "0.25.0",
                        &"c".repeat(40),
                        "0.25.0",
                        "failed",
                        10,
                    ),
                )?;
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();
        f_after_fail_new.up.sweep().await;
        let promoted = f_after_fail_new
            .store
            .read(|c| store_nodes::upgrade_latest(c, "n_a"))
            .unwrap()
            .unwrap();
        assert_ne!(promoted.operation_id, "nup_failed_c");
        assert_eq!(promoted.commit_sha, "d".repeat(40));
        assert_eq!(
            ended(&f_after_fail_new, &promoted.operation_id).await.phase,
            "succeeded"
        );
        assert_eq!(f_after_fail_new.node.staged_upgrades().len(), 1);

        // 3. Different version -> unchanged auto-upgrade behavior.
        let f_ver = fixture(true, Some(build("0.26.0", 'd')), 1000);
        f_ver.node.set_build(Some(build("0.25.0", 'b')));
        f_ver
            .store
            .write(|tx| {
                store_nodes::set_upgrade_default(tx, "auto", 1)?;
                store_nodes::upgrade_insert(
                    tx,
                    &seed_row(
                        "nup_prev_25",
                        "0.25.0",
                        &"b".repeat(40),
                        "0.24.0",
                        "succeeded",
                        10,
                    ),
                )?;
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();
        f_ver.up.sweep().await;
        let next = f_ver
            .store
            .read(|c| store_nodes::upgrade_latest(c, "n_a"))
            .unwrap()
            .unwrap();
        assert_eq!(next.version, "0.26.0");
        assert_eq!(ended(&f_ver, &next.operation_id).await.phase, "succeeded");
        assert_eq!(f_ver.node.staged_upgrades().len(), 1);

        // 4. Dev builds without a commit retain today's behavior.
        let dev_empty_commit = fixture(
            true,
            Some(BuildIdentity {
                version: "0.25.0".into(),
                commit: String::new(),
                target: TARGET.into(),
            }),
            1000,
        );
        dev_empty_commit.node.set_build(Some(build("0.25.0", 'a')));
        dev_empty_commit
            .store
            .write(|tx| {
                store_nodes::set_upgrade_default(tx, "auto", 1)?;
                store_nodes::upgrade_insert(
                    tx,
                    &seed_row(
                        "nup_dev_25",
                        "0.25.0",
                        &"a".repeat(40),
                        "0.24.0",
                        "failed",
                        10,
                    ),
                )?;
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();
        dev_empty_commit.up.sweep().await;
        assert!(dev_empty_commit.node.staged_upgrades().is_empty());

        let dev_none = fixture(true, None, 1000);
        dev_none
            .store
            .write(|tx| store_nodes::set_upgrade_default(tx, "auto", 1))
            .unwrap();
        let seen_none = dev_none.up.look("n_a").await;
        assert_eq!(
            dev_none.up.assess(seen_none.as_ref()),
            UpgradeAssessment::HubDevBuild
        );
        dev_none.up.sweep().await;
        assert!(dev_none.node.staged_upgrades().is_empty());
    }

    #[tokio::test]
    async fn settle_same_version_upgrade_succeeds_only_after_node_reports_new_commit() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct ScriptedUpgradeDiscovery {
            base: Arc<FakeNode>,
            status: Mutex<NodeUpgradeState>,
            status_calls: AtomicUsize,
            abandoned: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl Discovery for ScriptedUpgradeDiscovery {
            async fn history(&self, page: PageRequest) -> ApiResult<Page<HistoryEntry>> {
                self.base.history(page).await
            }
            async fn import_history(&self, c: Command<HistoryImport>) -> ApiResult<Receipt> {
                self.base.import_history(c).await
            }
            async fn import_page(
                &self,
                import: OperationId,
                page: PageRequest,
            ) -> ApiResult<ImportedPage> {
                self.base.import_page(import, page).await
            }
            async fn locate(&self, source: HistoryRef) -> ApiResult<HistoryLocation> {
                self.base.locate(source).await
            }
            async fn set_session_capacity(&self, sessions: u32) -> ApiResult<()> {
                self.base.set_session_capacity(sessions).await
            }
            async fn probe(&self, fresh: bool) -> ApiResult<Capabilities> {
                self.base.probe(fresh).await
            }
            async fn probe_build(&self) -> ApiResult<upgrade_v1::ProbeBuildResponse> {
                self.base.probe_build().await
            }
            async fn upgrade_switch(&self, s: UpgradeSwitch) -> ApiResult<NodeUpgradeState> {
                if s.abandon {
                    self.abandoned.fetch_add(1, Ordering::SeqCst);
                    let mut st = self.status.lock().unwrap();
                    st.phase = "abandoned".into();
                    return Ok(st.clone());
                }
                Ok(self.status.lock().unwrap().clone())
            }
            async fn upgrade_status(&self, _: OperationId) -> ApiResult<NodeUpgradeState> {
                self.status_calls.fetch_add(1, Ordering::SeqCst);
                Ok(self.status.lock().unwrap().clone())
            }
        }

        struct ScriptedFleet(Arc<ScriptedUpgradeDiscovery>);
        impl Fleet for ScriptedFleet {
            fn discovery(&self, _: &NodeId) -> Arc<dyn Discovery> {
                self.0.clone()
            }
            fn link_snapshot(&self, _: &str) -> super::super::LinkSnapshot {
                test_normal_snapshot(Some(TEST_LINK_GENERATION))
            }
            fn hold(&self, _: &str, _: bool) {}
        }

        let make = |op: &str, node_build: BuildIdentity, target_commit: &str, init_phase: &str| {
            let dir = tempfile::tempdir().unwrap();
            let store =
                Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
            store.ensure_workspace().unwrap();
            steve_store::testkit::hub::hub_fixtures::seed_nodes(&store).unwrap();
            let base = FakeNode::new("n_a");
            base.set_upgradable(true);
            base.set_build(Some(node_build));
            let disc = Arc::new(ScriptedUpgradeDiscovery {
                base: base.clone(),
                status: Mutex::new(NodeUpgradeState {
                    operation: OperationId::new(op).unwrap(),
                    phase: init_phase.into(),
                    version: "0.25.0".into(),
                    previous: Some("0.25.0".into()),
                    error: (init_phase == "rolled_back" || init_phase == "failed")
                        .then(|| "switch failed".into()),
                    failure: None,
                    updated: Timestamp(1),
                }),
                status_calls: AtomicUsize::new(0),
                abandoned: AtomicUsize::new(0),
            });
            let row = UpgradeRow {
                operation_id: op.into(),
                node_id: "n_a".into(),
                version: "0.25.0".into(),
                commit_sha: target_commit.into(),
                target: TARGET.into(),
                from_version: Some("0.25.0".into()),
                artifact: format!("{ARTIFACT_PREFIX}{op}"),
                file: String::new(),
                sha256: String::new(),
                size: 0,
                requested_by: NODE_UPGRADE_REQUESTER_HUB.into(),
                force: false,
                phase: "switching".into(),
                cancelled_from: None,
                error: None,
                failure: None,
                created: 1,
                updated: 1,
            };
            store
                .write(|tx| store_nodes::upgrade_insert(tx, &row))
                .unwrap();
            let timing = Timing {
                poll: Duration::from_millis(15),
                stage_stall: Duration::from_secs(5),
                drain: Duration::from_secs(1),
                health: Duration::from_secs(1),
                probe: BUILD_PROBE_TIMEOUT,
            };
            let up = Upgrades::with(
                store.clone(),
                dir.path().join("data"),
                Arc::new(ScriptedFleet(disc.clone())),
                timing,
                Some(build("0.25.0", 'b')),
                None,
            );
            (dir, store, base, disc, up, row)
        };

        // 1. Staged on Hub restart while Node still reports old commit -> abandoned/failed, not succeeded.
        let (_d1, _s1, _b1, disc1, up1, row1) = make(
            "nup_settle_staged",
            build("0.25.0", 'a'),
            &"b".repeat(40),
            "staged",
        );
        up1.settle(row1).await;
        let r1 = up1.row("nup_settle_staged").await.unwrap();
        assert_eq!(r1.phase, "failed");
        assert_eq!(disc1.abandoned.load(Ordering::SeqCst), 1);

        // 2. Switching while Node still reports 0.25.0@a -> stays switching until Node switches to @b.
        let (_d2, _s2, base2, disc2, up2, row2) = make(
            "nup_settle_switch",
            build("0.25.0", 'a'),
            &"b".repeat(40),
            "switching",
        );
        let up2_task = up2.clone();
        let handle = tokio::spawn(async move { up2_task.settle(row2).await });
        steve_runtime::testkit::eventually_sync("settle polls switching status", || {
            disc2.status_calls.load(Ordering::SeqCst) >= 3
        })
        .await;
        assert_eq!(
            up2.row("nup_settle_switch").await.unwrap().phase,
            "switching",
            "must not mark same-version upgrade succeeded while Node still runs old commit"
        );
        base2.set_build(Some(build("0.25.0", 'b')));
        disc2.status.lock().unwrap().phase = "succeeded".into();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .unwrap()
            .unwrap();
        let r2 = up2.row("nup_settle_switch").await.unwrap();
        assert_eq!(r2.phase, "succeeded");
        assert_eq!(up2.seen("n_a").unwrap().build, Some(build("0.25.0", 'b')));

        // 3. Node rolled back on old commit stays rolled_back; Node already on new commit settles succeeded.
        let (_d3, _s3, _b3, _disc3, up3, row3) = make(
            "nup_settle_rb",
            build("0.25.0", 'a'),
            &"b".repeat(40),
            "rolled_back",
        );
        up3.settle(row3).await;
        assert_eq!(up3.row("nup_settle_rb").await.unwrap().phase, "rolled_back");

        let (_d4, _s4, _b4, _disc4, up4, row4) = make(
            "nup_settle_obs",
            build("0.25.0", 'b'),
            &"b".repeat(40),
            "failed",
        );
        up4.settle(row4).await;
        assert_eq!(up4.row("nup_settle_obs").await.unwrap().phase, "succeeded");

        // 4. Dev/legacy row without commit_sha keeps version-only match.
        let (_d5, _s5, _b5, _disc5, up5, row5) =
            make("nup_settle_dev", build("0.25.0", 'a'), "", "staged");
        up5.settle(row5).await;
        assert_eq!(up5.row("nup_settle_dev").await.unwrap().phase, "succeeded");

        // 5. Hub restarted while draining -> settle derives Draining step from row.phase.
        let (_d6, _s6, _b6, _disc6, up6, mut row6) = make(
            "nup_settle_draining",
            build("0.25.0", 'a'),
            &"b".repeat(40),
            "staged",
        );
        row6.phase = "draining".into();
        up6.settle(row6).await;
        let r6 = up6.row("nup_settle_draining").await.unwrap();
        assert_eq!(r6.phase, "failed");
        let f6 = r6.failure.expect("structured HubRestarted failure");
        assert_eq!(f6.step, NodeUpgradeStep::Draining);
        assert_eq!(f6.code, NodeUpgradeFailureCode::HubRestarted);
        assert!(!f6.switched);

        // 6. Hub restarted while row was `staging` after Node already reached `staged` -> Draining step.
        let (_d7, _s7, _b7, _disc7, up7, mut row7) = make(
            "nup_settle_staged_node",
            build("0.25.0", 'a'),
            &"b".repeat(40),
            "staged",
        );
        row7.phase = "staging".into();
        up7.settle(row7).await;
        let r7 = up7.row("nup_settle_staged_node").await.unwrap();
        assert_eq!(r7.phase, "failed");
        let f7 = r7.failure.expect("structured HubRestarted failure");
        assert_eq!(f7.step, NodeUpgradeStep::Draining);
        assert_eq!(f7.code, NodeUpgradeFailureCode::HubRestarted);
        assert!(!f7.switched);
    }

    struct StagingDiscovery {
        base: Arc<FakeNode>,
        phase: Mutex<String>,
        op_phases: Mutex<HashMap<String, String>>,
        outcome_error: Mutex<Option<String>>,
        outcome_failure: Mutex<Option<NodeUpgradeFailure>>,
        staged_ask: Mutex<Option<NodeUpgrade>>,
        stage_calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Discovery for StagingDiscovery {
        async fn history(&self, page: PageRequest) -> ApiResult<Page<HistoryEntry>> {
            self.base.history(page).await
        }
        async fn import_history(&self, c: Command<HistoryImport>) -> ApiResult<Receipt> {
            self.base.import_history(c).await
        }
        async fn import_page(
            &self,
            import: OperationId,
            page: PageRequest,
        ) -> ApiResult<ImportedPage> {
            self.base.import_page(import, page).await
        }
        async fn locate(&self, source: HistoryRef) -> ApiResult<HistoryLocation> {
            self.base.locate(source).await
        }
        async fn set_session_capacity(&self, sessions: u32) -> ApiResult<()> {
            self.base.set_session_capacity(sessions).await
        }
        async fn probe(&self, fresh: bool) -> ApiResult<Capabilities> {
            self.base.probe(fresh).await
        }
        async fn probe_build(&self) -> ApiResult<upgrade_v1::ProbeBuildResponse> {
            self.base.probe_build().await
        }
        async fn upgrade_stage(&self, upgrade: NodeUpgrade) -> ApiResult<NodeUpgradeState> {
            let op = upgrade.operation.clone();
            let v = upgrade.build.version.clone();
            let current_phase = {
                let mut phase = self.phase.lock().unwrap();
                if *phase == "abandoned" {
                    *phase = "staging".into();
                }
                phase.clone()
            };
            *self.staged_ask.lock().unwrap() = Some(upgrade);
            self.stage_calls.fetch_add(1, Ordering::SeqCst);
            Ok(NodeUpgradeState {
                operation: op,
                phase: current_phase,
                version: v,
                previous: Some("1.0.0".into()),
                error: self.outcome_error.lock().unwrap().clone(),
                failure: self.outcome_failure.lock().unwrap().clone(),
                updated: Timestamp(1),
            })
        }
        async fn upgrade_switch(&self, s: UpgradeSwitch) -> ApiResult<NodeUpgradeState> {
            if s.abandon {
                self.op_phases
                    .lock()
                    .unwrap()
                    .insert(s.operation.as_str().to_string(), "abandoned".into());
                if self
                    .staged_ask
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_none_or(|a| a.operation == s.operation)
                {
                    *self.phase.lock().unwrap() = "abandoned".into();
                }
                return Ok(NodeUpgradeState {
                    operation: s.operation,
                    phase: "abandoned".into(),
                    version: "2.0.0".into(),
                    previous: Some("1.0.0".into()),
                    error: None,
                    failure: None,
                    updated: Timestamp(1),
                });
            }
            self.base.set_build(Some(build("2.0.0", 'b')));
            *self.phase.lock().unwrap() = "succeeded".into();
            Ok(NodeUpgradeState {
                operation: s.operation,
                phase: "succeeded".into(),
                version: "2.0.0".into(),
                previous: Some("1.0.0".into()),
                error: None,
                failure: None,
                updated: Timestamp(1),
            })
        }
        async fn upgrade_status(&self, op: OperationId) -> ApiResult<NodeUpgradeState> {
            let phase = self
                .op_phases
                .lock()
                .unwrap()
                .get(op.as_str())
                .cloned()
                .unwrap_or_else(|| self.phase.lock().unwrap().clone());
            Ok(NodeUpgradeState {
                operation: op,
                phase,
                version: "2.0.0".into(),
                previous: Some("1.0.0".into()),
                error: self.outcome_error.lock().unwrap().clone(),
                failure: self.outcome_failure.lock().unwrap().clone(),
                updated: Timestamp(1),
            })
        }
    }

    struct StagingFleet {
        disc: Arc<StagingDiscovery>,
        transfers: Arc<super::super::transfer::TransferBoard>,
    }

    impl Fleet for StagingFleet {
        fn discovery(&self, _: &NodeId) -> Arc<dyn Discovery> {
            self.disc.clone()
        }
        fn link_snapshot(&self, _: &str) -> super::super::LinkSnapshot {
            test_normal_snapshot(Some(TEST_LINK_GENERATION))
        }
        fn hold(&self, _: &str, _: bool) {}
        fn upgrade_transfers(&self) -> Option<Arc<super::super::transfer::TransferBoard>> {
            Some(self.transfers.clone())
        }
    }

    fn staging_fixture(
        stage_stall: Duration,
        poll: Duration,
    ) -> (
        tempfile::TempDir,
        Store,
        PathBuf,
        Arc<StagingDiscovery>,
        Arc<Upgrades>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        steve_store::testkit::hub::hub_fixtures::seed_nodes(&store).unwrap();
        let release = dir.path().join("release");
        std::fs::create_dir_all(release.join("bin")).unwrap();
        let hub = build("2.0.0", 'b');
        std::fs::write(
            release.join("release.json"),
            json!({"format_version":1,"version":hub.version,"commit":hub.commit}).to_string(),
        )
        .unwrap();
        std::fs::write(release.join("bin/steve-node"), vec![0x5au8; 8192]).unwrap();
        std::fs::write(release.join("bin/steve"), b"maintenance CLI fixture\n").unwrap();
        let base = FakeNode::new("n_a");
        base.set_upgradable(true);
        base.set_build(Some(build("1.0.0", 'a')));
        let disc = Arc::new(StagingDiscovery {
            base,
            phase: Mutex::new("staging".into()),
            op_phases: Mutex::new(HashMap::new()),
            outcome_error: Mutex::new(None),
            outcome_failure: Mutex::new(None),
            staged_ask: Mutex::new(None),
            stage_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let fleet = Arc::new(StagingFleet {
            disc: disc.clone(),
            transfers: Arc::new(super::super::transfer::TransferBoard::default()),
        });
        let timing = Timing {
            poll,
            stage_stall,
            drain: Duration::from_secs(1),
            health: Duration::from_secs(1),
            probe: BUILD_PROBE_TIMEOUT,
        };
        let data = dir.path().join("data");
        let up = Upgrades::with(
            store.clone(),
            data.clone(),
            fleet,
            timing,
            Some(hub),
            Some(release),
        );
        (dir, store, data, disc, up)
    }

    #[tokio::test]
    async fn slow_continuous_fetcher_exceeds_stall_window_and_succeeds() {
        let (_dir, store, data, disc, up) =
            staging_fixture(Duration::from_secs(600), Duration::from_secs(5));
        up.look("n_a").await.unwrap();
        let op = up.start("n_a", "u", false).await.unwrap();
        let ask = loop {
            if let Some(a) = disc.staged_ask.lock().unwrap().clone() {
                break a;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let n = NodeId::new("n_a").unwrap();
        let op_id = OperationId::new(op.clone()).unwrap();
        let mut offset = 0u64;
        // Freeze time once staging has begun and verify 18 minutes of steady chunks survive a
        // 10-minute inactivity stall window deterministically.
        tokio::time::pause();
        for _ in 0..9 {
            let chunk = read_chunk(
                &store,
                &data,
                &n,
                &op_id,
                &ask.artifact,
                offset,
                16,
                Some(&up.transfers()),
            )
            .unwrap();
            offset += chunk.bytes.len() as u64;
            assert!(!chunk.eof);
            tokio::time::advance(Duration::from_secs(120)).await;
            tokio::task::yield_now().await;
        }
        loop {
            let chunk = read_chunk(
                &store,
                &data,
                &n,
                &op_id,
                &ask.artifact,
                offset,
                256 * 1024,
                Some(&up.transfers()),
            )
            .unwrap();
            offset += chunk.bytes.len() as u64;
            if chunk.eof {
                break;
            }
        }
        assert_eq!(offset, ask.size);
        *disc.phase.lock().unwrap() = "staged".into();
        tokio::time::advance(Duration::from_secs(6)).await;
        tokio::task::yield_now().await;
        tokio::time::resume();
        let done = loop {
            let r = up.row(&op).await.unwrap();
            if UPGRADE_DONE.contains(&r.phase.as_str()) {
                break r;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(done.phase, "succeeded", "{:?}", done.error);
    }

    #[tokio::test]
    async fn stalled_node_fails_naming_bytes_and_stall_duration() {
        let (_dir, store, data, disc, up) =
            staging_fixture(Duration::from_millis(120), Duration::from_millis(15));
        up.look("n_a").await.unwrap();
        let op = up.start("n_a", "u", false).await.unwrap();
        let ask = loop {
            if let Some(a) = disc.staged_ask.lock().unwrap().clone() {
                break a;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let n = NodeId::new("n_a").unwrap();
        let op_id = OperationId::new(op.clone()).unwrap();
        let half = (ask.size / 2).max(1) as u32;
        let chunk = read_chunk(
            &store,
            &data,
            &n,
            &op_id,
            &ask.artifact,
            0,
            half,
            Some(&up.transfers()),
        )
        .unwrap();
        assert!(!chunk.eof);
        let ended_row = loop {
            let r = up.row(&op).await.unwrap();
            if UPGRADE_DONE.contains(&r.phase.as_str()) {
                break r;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        };
        assert_eq!(ended_row.phase, "failed");
        let plain = ended_row.error.clone().unwrap_or_default();
        let failure = ended_row.failure.clone().expect("structured stall failure");
        assert_eq!(failure.step, NodeUpgradeStep::Staging);
        assert_eq!(failure.code, NodeUpgradeFailureCode::StageStall);
        assert!(!failure.switched);
        assert_eq!(failure.path, Some(NodeUpgradeTransferPath::Link));
        assert_eq!(failure.done, Some(chunk.bytes.len() as u64));
        assert_eq!(failure.total, Some(ask.size));
        assert_eq!(failure.duration_ms, Some(120));
        assert!(
            plain.contains("link")
                && plain.contains("120 ms")
                && plain.contains(&super::super::transfer::format_bytes(
                    chunk.bytes.len() as u64
                ))
                && plain.contains(&super::super::transfer::format_bytes(ask.size)),
            "unexpected stall error: {plain}"
        );
        let node = store
            .read(|db| store_nodes::get(db, "n_a"))
            .unwrap()
            .unwrap();
        let req = UpgradeRequester {
            is_self: true,
            name: Some("Alice".into()),
        };
        let viewed = up.view(
            &node,
            "notify",
            Some(&ended_row),
            Some(&req),
            &up.fleet.link_snapshot(&node.node_id),
            None,
        );
        assert_eq!(viewed["latest"]["error"], plain);
        assert_eq!(viewed["latest"]["failure"]["code"], "stage_stall");
        assert_eq!(viewed["latest"]["failure"]["switched"], false);
        assert_eq!(viewed["latest"]["requested_by_self"], true);
        assert_eq!(viewed["latest"]["requested_by_name"], "Alice");
    }

    #[tokio::test]
    async fn unpack_timeout_after_all_bytes_served_fails_clearly() {
        let (_dir, store, data, disc, up) =
            staging_fixture(Duration::from_millis(120), Duration::from_millis(15));
        up.look("n_a").await.unwrap();
        let op = up.start("n_a", "u", false).await.unwrap();
        let ask = loop {
            if let Some(a) = disc.staged_ask.lock().unwrap().clone() {
                break a;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let n = NodeId::new("n_a").unwrap();
        let op_id = OperationId::new(op.clone()).unwrap();
        let chunk = read_chunk(
            &store,
            &data,
            &n,
            &op_id,
            &ask.artifact,
            0,
            256 * 1024,
            Some(&up.transfers()),
        )
        .unwrap();
        assert!(chunk.eof);
        let ended_row = loop {
            let r = up.row(&op).await.unwrap();
            if UPGRADE_DONE.contains(&r.phase.as_str()) {
                break r;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        };
        assert_eq!(ended_row.phase, "failed");
        let plain = ended_row.error.clone().unwrap_or_default();
        let failure = ended_row
            .failure
            .clone()
            .expect("structured unpack timeout failure");
        assert_eq!(failure.step, NodeUpgradeStep::Staging);
        assert_eq!(failure.code, NodeUpgradeFailureCode::UnpackTimeout);
        assert!(!failure.switched);
        assert_eq!(failure.path, Some(NodeUpgradeTransferPath::Link));
        assert_eq!(failure.done, Some(ask.size));
        assert_eq!(failure.total, Some(ask.size));
        assert_eq!(failure.duration_ms, Some(120));
        assert!(
            plain.contains("120 ms")
                && plain.contains(&super::super::transfer::format_bytes(ask.size)),
            "unexpected unpack timeout error: {plain}"
        );
    }

    #[tokio::test]
    async fn concurrent_same_target_artifacts_yield_intact_archives() {
        let f = fixture(true, Some(build("2.0.0", 'b')), 1000);
        let target = build("2.0.0", 'b');
        let res = futures::future::join_all([
            f.up.artifact_pinned("nup_race_1", &target),
            f.up.artifact_pinned("nup_race_2", &target),
            f.up.artifact_pinned("nup_race_3", &target),
            f.up.artifact_pinned("nup_race_4", &target),
        ])
        .await;
        let first = res[0].as_ref().expect("artifact 1");
        let expected_name = format!("{}.tar.gz", first.1);
        assert_eq!(
            first.0.file_name().unwrap().to_str().unwrap(),
            expected_name
        );
        let bytes = std::fs::read(&first.0).unwrap();
        assert_eq!(hex::encode(Sha256::digest(&bytes)), first.1);
        assert_eq!(bytes.len() as u64, first.2);
        for item in &res[1..] {
            let got = item.as_ref().expect("concurrent artifact");
            assert_eq!((&got.0, &got.1, got.2), (&first.0, &first.1, first.2));
        }
        let entries: Vec<String> = std::fs::read_dir(f.data.join("node-upgrades"))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![expected_name], "no stray temp files");
    }

    #[tokio::test]
    async fn own_bundle_and_artifact_are_byte_identical_across_calls() {
        let f = fixture(true, Some(build("2.0.0", 'b')), 1000);
        let release = f.up.release_dir.clone().unwrap();
        let target = build("2.0.0", 'b');
        let raw1 = own_bundle(&release, &target).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let raw2 = own_bundle(&release, &target).unwrap();
        let sha1 = hex::encode(Sha256::digest(&raw1));
        assert_eq!(sha1, hex::encode(Sha256::digest(&raw2)));
        assert_eq!(raw1, raw2, "own_bundle output must be byte-identical");
        eprintln!(
            "own_bundle header={:02x?} sha256={} len={}",
            &raw1[..10],
            sha1,
            raw1.len()
        );
        // Record gzip header determinism facts: [1f, 8b, 08, flags, mtime(4), xfl, os].
        assert_eq!(
            &raw1[..8],
            &[0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00]
        );

        let a1 = f.up.artifact_pinned("nup_det_1", &target).await.unwrap();
        let a2 = f.up.artifact_pinned("nup_det_2", &target).await.unwrap();
        assert_eq!((a1.0, a1.1, a1.2), (a2.0, a2.1, a2.2));
    }

    #[tokio::test]
    async fn view_includes_transfer_while_staging_and_clears_after() {
        let f = fixture(true, Some(build("2.0.0", 'b')), 1000);
        let row = UpgradeRow {
            operation_id: "nup_view".into(),
            node_id: "n_a".into(),
            version: "2.0.0".into(),
            commit_sha: "b".repeat(40),
            target: TARGET.into(),
            from_version: Some("1.0.0".into()),
            artifact: format!("{ARTIFACT_PREFIX}nup_view"),
            file: f.data.join("node-upgrades/x.tar.gz").display().to_string(),
            sha256: "a".repeat(64),
            size: 1000,
            requested_by: "u".into(),
            force: false,
            phase: "staging".into(),
            cancelled_from: None,
            error: None,
            failure: None,
            created: 1,
            updated: 1,
        };
        f.store
            .write(|tx| store_nodes::upgrade_insert(tx, &row))
            .unwrap();
        f.up.transfers().begin("nup_view", 1000);
        f.up.transfers()
            .record_chunk("nup_view", NodeUpgradeTransferPath::Http, 0, 400, 1000);
        let node = f
            .store
            .read(|db| store_nodes::get(db, "n_a"))
            .unwrap()
            .unwrap();
        let v = f.up.view(
            &node,
            "notify",
            Some(&row),
            None,
            &f.fleet.link_snapshot(&node.node_id),
            None,
        );
        assert_eq!(v["transfer"]["done"], 400);
        assert_eq!(v["transfer"]["total"], 1000);
        assert_eq!(v["transfer"]["path"], "http");
        assert_eq!(v["transfer"]["restarts"], 0);
        assert!(v["transfer"]["last_byte_at"].as_i64().is_some());

        assert!(matches!(
            f.up.phase("nup_view", "staged", None, None).await,
            PhaseTransition::Transitioned
        ));
        let updated = f.up.row("nup_view").await.unwrap();
        let v_after = f.up.view(
            &node,
            "notify",
            Some(&updated),
            None,
            &f.fleet.link_snapshot(&node.node_id),
            None,
        );
        assert!(v_after["transfer"].is_null());
    }

    #[tokio::test]
    async fn view_uses_structured_failure_column_and_never_parses_v1_error_text() {
        let f = fixture(true, Some(build("2.0.0", 'b')), 1000);
        let mut dl_stall = NodeUpgradeFailure::new(
            NodeUpgradeStep::Staging,
            NodeUpgradeFailureCode::DownloadStall,
            false,
        );
        dl_stall.path = Some(NodeUpgradeTransferPath::Http);
        dl_stall.offset = Some(12 * 1024 * 1024);
        dl_stall.total = Some(93 * 1024 * 1024);
        dl_stall.duration_ms = Some(90_000);
        let (msg, f_dl) = classify_node_failure(
            Some(dl_stall),
            Some("node download stalled at offset 12582912"),
            "failed",
            NodeUpgradeStep::Staging,
            None,
        );
        assert_eq!(msg, "node download stalled at offset 12582912");
        assert_eq!(f_dl.code, NodeUpgradeFailureCode::DownloadStall);
        assert_eq!(f_dl.offset, Some(12 * 1024 * 1024));
        assert!(!f_dl.switched);

        // Frozen v1 `rolled_back` without structured failure classifies as `RolledBack`, keeping
        // raw text in `detail` without assuming a cause.
        let (v1_msg, f_v1_rb) = classify_node_failure(
            None,
            Some("candidate process exited early"),
            "rolled_back",
            NodeUpgradeStep::Switching,
            None,
        );
        assert_eq!(v1_msg, "candidate process exited early");
        assert_eq!(f_v1_rb.step, NodeUpgradeStep::Switching);
        assert_eq!(f_v1_rb.code, NodeUpgradeFailureCode::RolledBack);
        assert!(f_v1_rb.switched);
        assert_eq!(
            f_v1_rb.detail.as_deref(),
            Some("candidate process exited early")
        );

        // Ordinary-mode explicit `RollbackFailedHealth` stays intact.
        let explicit_rb = NodeUpgradeFailure::new(
            NodeUpgradeStep::Linking,
            NodeUpgradeFailureCode::RollbackFailedHealth,
            true,
        );
        let (_, f_explicit_rb) = classify_node_failure(
            Some(explicit_rb),
            Some("never re-linked within 30 s"),
            "rolled_back",
            NodeUpgradeStep::Switching,
            None,
        );
        assert_eq!(
            f_explicit_rb.code,
            NodeUpgradeFailureCode::RollbackFailedHealth
        );
        assert!(f_explicit_rb.switched);

        // Frozen v1 JSON-shaped text in `error` is never parsed into structured failure fields.
        let raw_json_like = r#"{"code":"checksum_mismatch","step":"staging"}"#;
        let (raw_msg, f_raw) = classify_node_failure(
            None,
            Some(raw_json_like),
            "failed",
            NodeUpgradeStep::Staging,
            None,
        );
        assert_eq!(raw_msg, raw_json_like);
        assert_eq!(f_raw.code, NodeUpgradeFailureCode::NodeFailed);
        assert_eq!(f_raw.detail.as_deref(), Some(raw_json_like));

        let mut sha = NodeUpgradeFailure::new(
            NodeUpgradeStep::Staging,
            NodeUpgradeFailureCode::ChecksumMismatch,
            false,
        );
        sha.expected_sha256 = Some("a".repeat(64));
        sha.actual_sha256 = Some("b".repeat(64));
        let row = UpgradeRow {
            operation_id: "nup_sha".into(),
            node_id: "n_a".into(),
            version: "2.0.0".into(),
            commit_sha: "b".repeat(40),
            target: TARGET.into(),
            from_version: Some("1.0.0".into()),
            artifact: format!("{ARTIFACT_PREFIX}nup_sha"),
            file: String::new(),
            sha256: "a".repeat(64),
            size: 1000,
            requested_by: "usr_bob".into(),
            force: false,
            phase: "failed".into(),
            cancelled_from: None,
            error: Some("sha256 mismatch on archive".into()),
            failure: Some(sha),
            created: 1,
            updated: 2,
        };
        let node = f
            .store
            .read(|db| store_nodes::get(db, "n_a"))
            .unwrap()
            .unwrap();
        let req = UpgradeRequester {
            is_self: false,
            name: Some("Bob".into()),
        };
        let v_sha = f.up.view(
            &node,
            "notify",
            Some(&row),
            Some(&req),
            &f.fleet.link_snapshot(&node.node_id),
            None,
        );
        assert_eq!(v_sha["latest"]["error"], "sha256 mismatch on archive");
        assert_eq!(v_sha["latest"]["failure"]["code"], "checksum_mismatch");
        assert_eq!(v_sha["latest"]["failure"]["switched"], false);
        assert_eq!(v_sha["latest"]["requested_by_self"], false);
        assert_eq!(v_sha["latest"]["requested_by_name"], "Bob");

        // A row without structured failure metadata keeps raw error untouched and failure: null in `view()`.
        let mut without_failure = row.clone();
        without_failure.error = Some(raw_json_like.into());
        without_failure.failure = None;
        let v_without_failure = f.up.view(
            &node,
            "notify",
            Some(&without_failure),
            None,
            &f.fleet.link_snapshot(&node.node_id),
            None,
        );
        assert_eq!(v_without_failure["latest"]["error"], raw_json_like);
        assert!(v_without_failure["latest"]["failure"].is_null());
        assert_eq!(v_without_failure["latest"]["requested_by_self"], false);
        assert!(v_without_failure["latest"]["requested_by_name"].is_null());
    }

    #[tokio::test]
    async fn stream_phase_recheck_read_error_keeps_stream_and_progress_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("steve.sqlite3");
        let store = Store::open(&db_path, steve_store::NoPublisher).unwrap();
        // Corrupt main file and remove WAL/SHM sidecars so a fresh pooled reader cannot read cached pages.
        let _ = std::fs::remove_file(dir.path().join("steve.sqlite3-wal"));
        let _ = std::fs::remove_file(dir.path().join("steve.sqlite3-shm"));
        std::fs::write(&db_path, b"corrupt").unwrap();
        let checker = store_phase_checker(store);
        assert!(matches!(
            checker("nup_err".into()).await,
            PhaseProbe::ReadError(_)
        ));

        let archive = dir.path().join("archive.tar.gz");
        let payload = vec![0x7au8; 256];
        std::fs::write(&archive, &payload).unwrap();
        let file = tokio::fs::File::open(&archive).await.unwrap();
        let transfers = Arc::new(TransferBoard::default());
        transfers.begin("nup_err", payload.len() as u64);
        let cancel_rx = transfers.open_http("nup_err", 0).unwrap();
        let err_checker: PhaseChecker =
            Arc::new(|_| Box::pin(async { PhaseProbe::ReadError("pool timeout".into()) }));
        let state = ArchiveStreamState {
            node_id: "n_a".into(),
            op: "nup_err".into(),
            file,
            pos: 0,
            remaining: payload.len() as u64,
            total: payload.len() as u64,
            buf: vec![0u8; STREAM_CHUNK_BYTES],
            cancel_rx,
            check_phase: err_checker,
            pending_check: None,
            transfers: transfers.clone(),
            last_check: tokio::time::Instant::now() - Duration::from_secs(5),
            started: std::time::Instant::now(),
        };
        let (bytes, mut next_state) = next_archive_chunk(state)
            .await
            .expect("read error keeps stream open")
            .expect("yields archive chunk");
        assert_eq!(bytes.as_ref(), payload.as_slice());
        assert_eq!(transfers.snapshot("nup_err").unwrap().done, 256);

        // Drain any background probe before testing LeftStaging deterministically.
        if let Some(handle) = next_state.pending_check.take() {
            let _ = handle.await;
        }
        // LeftStaging terminates this stream without deleting TransferBoard entry (only phase() deletes it).
        let left_checker: PhaseChecker = Arc::new(|_| Box::pin(async { PhaseProbe::LeftStaging }));
        next_state.remaining = 10;
        next_state.check_phase = left_checker;
        next_state.last_check = tokio::time::Instant::now() - Duration::from_secs(5);
        assert!(next_archive_chunk(next_state).await.is_err());
        assert!(
            transfers.is_active("nup_err"),
            "stream exit alone must not wipe TransferBoard entry"
        );

        // Slow DB phase recheck never blocks streaming archive bytes.
        const NON_BLOCKING_READ_BUDGET: Duration = Duration::from_secs(5);
        let slow_file = tokio::fs::File::open(&archive).await.unwrap();
        let slow_cancel = transfers.open_http("nup_err", 0).unwrap();
        let slow_checker: PhaseChecker = Arc::new(|_| Box::pin(futures::future::pending()));
        let slow_state = ArchiveStreamState {
            node_id: "n_a".into(),
            op: "nup_err".into(),
            file: slow_file,
            pos: 0,
            remaining: payload.len() as u64,
            total: payload.len() as u64,
            buf: vec![0u8; STREAM_CHUNK_BYTES],
            cancel_rx: slow_cancel,
            check_phase: slow_checker,
            pending_check: None,
            transfers: transfers.clone(),
            last_check: tokio::time::Instant::now() - Duration::from_secs(5),
            started: std::time::Instant::now(),
        };
        let (slow_bytes, slow_next) =
            tokio::time::timeout(NON_BLOCKING_READ_BUDGET, next_archive_chunk(slow_state))
                .await
                .expect("slow phase recheck must not stall archive reads")
                .expect("chunk ok")
                .expect("chunk present");
        assert_eq!(slow_bytes.as_ref(), payload.as_slice());
        assert!(slow_next.pending_check.is_some());
        drop(slow_next);
    }

    #[tokio::test]
    async fn buffered_proxy_node_progress_survives_past_stall_window() {
        let (_dir, _store, _data, disc, up) =
            staging_fixture(Duration::from_secs(600), Duration::from_secs(5));
        up.look("n_a").await.unwrap();
        let op = up.start("n_a", "u", false).await.unwrap();
        let ask = loop {
            if let Some(a) = disc.staged_ask.lock().unwrap().clone() {
                break a;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        tokio::time::pause();
        let boards = up.transfers();
        assert!(boards.open_http(&op, 0).is_some());
        boards.record_chunk(&op, NodeUpgradeTransferPath::Http, 0, ask.size, ask.size);

        // Proxy drained 100% right away, then Node receives in 4-min slices across 16 min (> 10 min).
        for frac in 1..=4 {
            tokio::time::advance(Duration::from_secs(240)).await;
            tokio::task::yield_now().await;
            boards.record_node_received(&op, (ask.size * frac) / 4);
        }
        *disc.phase.lock().unwrap() = "staged".into();
        tokio::time::advance(Duration::from_secs(6)).await;
        tokio::task::yield_now().await;
        tokio::time::resume();
        let done = loop {
            let r = up.row(&op).await.unwrap();
            if UPGRADE_DONE.contains(&r.phase.as_str()) {
                break r;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(done.phase, "succeeded", "error: {:?}", done.error);
    }

    #[tokio::test]
    async fn buffered_proxy_node_stall_reports_stage_stall_not_unpack_timeout() {
        let (_dir, _store, _data, disc, up) =
            staging_fixture(Duration::from_secs(600), Duration::from_secs(5));
        up.look("n_a").await.unwrap();
        let op = up.start("n_a", "u", false).await.unwrap();
        let ask = loop {
            if let Some(a) = disc.staged_ask.lock().unwrap().clone() {
                break a;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        tokio::time::pause();
        let boards = up.transfers();
        assert!(boards.open_http(&op, 0).is_some());
        boards.record_chunk(&op, NodeUpgradeTransferPath::Http, 0, ask.size, ask.size);
        let partial = (ask.size / 2).max(1);
        boards.record_node_received(&op, partial);

        tokio::time::advance(Duration::from_secs(606)).await;
        tokio::task::yield_now().await;
        tokio::time::resume();
        let ended_row = loop {
            let r = up.row(&op).await.unwrap();
            if UPGRADE_DONE.contains(&r.phase.as_str()) {
                break r;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(ended_row.phase, "failed");
        let msg = ended_row.error.clone().unwrap_or_default();
        let failure = ended_row.failure.clone().expect("structured failure");
        assert_eq!(failure.code, NodeUpgradeFailureCode::StageStall);
        assert_eq!(failure.done, Some(partial));
        assert!(msg.contains("served "), "{msg}");
    }

    #[tokio::test]
    async fn http_resume_stall_below_global_done_reports_session_high() {
        let (_dir, _store, _data, disc, up) =
            staging_fixture(Duration::from_secs(600), Duration::from_secs(5));
        up.look("n_a").await.unwrap();
        let op = up.start("n_a", "u", false).await.unwrap();
        let ask = loop {
            if let Some(a) = disc.staged_ask.lock().unwrap().clone() {
                break a;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        tokio::time::pause();
        let boards = up.transfers();
        assert!(boards.open_http(&op, 0).is_some());
        boards.record_chunk(&op, NodeUpgradeTransferPath::Http, 0, ask.size, ask.size);
        tokio::time::advance(Duration::from_secs(300)).await;
        tokio::task::yield_now().await;

        let resume_start = (ask.size / 4).max(1);
        let resume_step = (ask.size / 4).max(1);
        assert!(boards.open_http(&op, resume_start).is_some());
        boards.record_chunk(
            &op,
            NodeUpgradeTransferPath::Http,
            resume_start,
            resume_step,
            ask.size,
        );
        let expected_high = resume_start + resume_step;
        assert!(expected_high < ask.size);

        tokio::time::advance(Duration::from_secs(606)).await;
        tokio::task::yield_now().await;
        tokio::time::resume();
        let ended_row = loop {
            let r = up.row(&op).await.unwrap();
            if UPGRADE_DONE.contains(&r.phase.as_str()) {
                break r;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(ended_row.phase, "failed");
        let failure = ended_row.failure.clone().expect("structured stall failure");
        assert_eq!(failure.code, NodeUpgradeFailureCode::StageStall);
        assert_eq!(failure.done, Some(expected_high));
    }

    #[tokio::test]
    async fn buffered_proxy_http_resume_clears_completed_at_and_succeeds() {
        let (_dir, _store, _data, disc, up) =
            staging_fixture(Duration::from_secs(600), Duration::from_secs(5));
        up.look("n_a").await.unwrap();
        let op = up.start("n_a", "u", false).await.unwrap();
        let ask = loop {
            if let Some(a) = disc.staged_ask.lock().unwrap().clone() {
                break a;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        tokio::time::pause();
        let boards = up.transfers();
        assert!(boards.open_http(&op, 0).is_some());
        boards.record_chunk(&op, NodeUpgradeTransferPath::Http, 0, ask.size, ask.size);

        tokio::time::advance(Duration::from_secs(300)).await;
        tokio::task::yield_now().await;
        // Node resumes from half past the Hub's flushed watermark, taking another 8 minutes.
        let half = ask.size / 2;
        assert!(boards.open_http(&op, half).is_some());
        assert!(boards.staging_state(&op).unwrap().completed_at.is_none());
        tokio::time::advance(Duration::from_secs(350)).await;
        tokio::task::yield_now().await;
        boards.record_chunk(
            &op,
            NodeUpgradeTransferPath::Http,
            half,
            ask.size - half,
            ask.size,
        );
        tokio::time::advance(Duration::from_secs(100)).await;
        tokio::task::yield_now().await;
        *disc.phase.lock().unwrap() = "staged".into();
        tokio::time::advance(Duration::from_secs(6)).await;
        tokio::task::yield_now().await;
        tokio::time::resume();
        let done = loop {
            let r = up.row(&op).await.unwrap();
            if UPGRADE_DONE.contains(&r.phase.as_str()) {
                break r;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(done.phase, "succeeded", "error: {:?}", done.error);
    }

    #[tokio::test]
    async fn repeated_http_reconnects_without_new_bytes_fail_with_stage_stall() {
        const STALL_PATIENCE_SECS: u64 = 600;
        const POLL_INTERVAL_SECS: u64 = 5;
        const RECONNECT_INTERVAL_SECS: u64 = 60;
        // 9 * 60 s = 540 s stays strictly inside STALL_PATIENCE (600 s) so the watchdog cannot
        // settle the operation while the loop asserts open_http is still active.
        const RECONNECTS_WITHIN_PATIENCE: u64 = 9;
        // Cross the remaining 60 s of patience plus one full 5 s poll tick and 1 s margin
        // (66 s << 600 s), so staging only stalls if none of the reconnects refreshed activity.
        const POLL_MARGIN_SECS: u64 = 1;
        const PAST_STALL_STEP_SECS: u64 = STALL_PATIENCE_SECS
            - RECONNECT_INTERVAL_SECS * RECONNECTS_WITHIN_PATIENCE
            + POLL_INTERVAL_SECS
            + POLL_MARGIN_SECS;
        // Real-time ceiling after resuming the clock for the spawned SQLite failure write to land.
        const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);
        const SETTLE_POLL: Duration = Duration::from_millis(10);

        let (_dir, _store, _data, disc, up) = staging_fixture(
            Duration::from_secs(STALL_PATIENCE_SECS),
            Duration::from_secs(POLL_INTERVAL_SECS),
        );
        up.look("n_a").await.unwrap();
        let op = up.start("n_a", "u", false).await.unwrap();
        let ask = loop {
            if let Some(a) = disc.staged_ask.lock().unwrap().clone() {
                break a;
            }
            tokio::time::sleep(SETTLE_POLL).await;
        };
        tokio::time::pause();
        let boards = up.transfers();
        let partial = (ask.size / 4).max(1);
        assert!(boards.open_http(&op, 0).is_some());
        boards.record_chunk(&op, NodeUpgradeTransferPath::Http, 0, ask.size, ask.size);
        boards.record_node_received(&op, partial);
        let initial_activity = boards
            .staging_state(&op)
            .expect("active staging entry")
            .last_byte_instant;

        // Node keeps reconnecting every 60 s inside the 10-min patience window without advancing
        // received bytes; the watchdog must stay armed with its original activity timestamp.
        for _ in 0..RECONNECTS_WITHIN_PATIENCE {
            tokio::time::advance(Duration::from_secs(RECONNECT_INTERVAL_SECS)).await;
            tokio::task::yield_now().await;
            assert!(boards.open_http(&op, partial).is_some());
            boards.record_chunk(
                &op,
                NodeUpgradeTransferPath::Http,
                partial,
                ask.size - partial,
                ask.size,
            );
            assert_eq!(
                boards
                    .staging_state(&op)
                    .expect("active staging entry")
                    .last_byte_instant,
                initial_activity,
                "reconnecting without advancing received bytes must not refresh stall activity"
            );
        }

        // Single step crosses stage_stall (540 s + 66 s = 606 s > 600 s + 5 s poll).
        tokio::time::advance(Duration::from_secs(PAST_STALL_STEP_SECS)).await;
        tokio::task::yield_now().await;
        tokio::time::resume();
        let ended_row = tokio::time::timeout(SETTLE_TIMEOUT, async {
            loop {
                let r = up.row(&op).await.unwrap();
                if UPGRADE_DONE.contains(&r.phase.as_str()) {
                    break r;
                }
                tokio::time::sleep(SETTLE_POLL).await;
            }
        })
        .await
        .expect("upgrade should settle to failed after crossing stage_stall");
        assert_eq!(ended_row.phase, "failed");
        let failure = ended_row.failure.expect("structured StageStall failure");
        assert_eq!(failure.code, NodeUpgradeFailureCode::StageStall);
        assert_eq!(failure.done, Some(partial));
    }

    #[tokio::test]
    async fn artifact_replaces_same_size_corrupted_file_on_sha_mismatch() {
        let f = fixture(true, Some(build("2.0.0", 'b')), 1000);
        let target = build("2.0.0", 'b');
        let first = f.up.artifact_pinned("nup_good", &target).await.unwrap();
        let corrupt = vec![0x00u8; first.2 as usize];
        assert_ne!(hex::encode(Sha256::digest(&corrupt)), first.1);
        std::fs::write(&first.0, &corrupt).unwrap();
        drop(first.3);

        let repaired = f.up.artifact_pinned("nup_repair", &target).await.unwrap();
        assert_eq!(repaired.0, first.0);
        assert_eq!(repaired.1, first.1);
        let on_disk = std::fs::read(&first.0).unwrap();
        assert_eq!(hex::encode(Sha256::digest(&on_disk)), first.1);
    }

    #[test]
    fn parse_byte_range_table() {
        let cases = [
            ("items=0-5", 100, RangeSpec::Full),
            ("BYTES=0-9", 100, RangeSpec::Partial(0, 9)),
            ("bytes=50-", 100, RangeSpec::Partial(50, 99)),
            ("bytes=-10", 100, RangeSpec::Partial(90, 99)),
            ("bytes=-500", 100, RangeSpec::Partial(0, 99)),
            ("bytes=-0", 100, RangeSpec::Unsatisfiable),
            ("bytes=100-", 100, RangeSpec::Unsatisfiable),
            ("bytes=0-1", 0, RangeSpec::Unsatisfiable),
            ("bytes=5-2", 100, RangeSpec::Full),
            ("bytes=+1-5", 100, RangeSpec::Full),
            ("bytes=0-1, 4-5", 100, RangeSpec::Full),
            (
                "bytes=99999999999999999999999999999-1",
                100,
                RangeSpec::Full,
            ),
            ("bytes=garbage", 100, RangeSpec::Full),
        ];
        for (raw, total, expected) in cases {
            assert_eq!(parse_byte_range(raw, total), expected, "raw={raw}");
        }
    }

    struct WithMetricsRecorder<F>(
        std::pin::Pin<Box<F>>,
        Arc<metrics_exporter_prometheus::PrometheusRecorder>,
    );

    impl<F: std::future::Future> std::future::Future for WithMetricsRecorder<F> {
        type Output = F::Output;
        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Self::Output> {
            let this = self.as_mut().get_mut();
            let recorder = Arc::clone(&this.1);
            metrics::with_local_recorder(recorder.as_ref(), || this.0.as_mut().poll(cx))
        }
    }

    fn seed_row(
        op: &str,
        version: &str,
        commit: &str,
        from: &str,
        phase: &str,
        at: i64,
    ) -> UpgradeRow {
        UpgradeRow {
            operation_id: op.into(),
            node_id: "n_a".into(),
            version: version.into(),
            commit_sha: commit.into(),
            target: TARGET.into(),
            from_version: Some(from.into()),
            artifact: format!("{ARTIFACT_PREFIX}{op}"),
            file: String::new(),
            sha256: String::new(),
            size: 0,
            requested_by: "u".into(),
            force: false,
            phase: phase.into(),
            cancelled_from: None,
            error: None,
            failure: None,
            created: at,
            updated: at,
        }
    }

    #[tokio::test]
    async fn cancel_during_staging_and_draining_abandons_ends_streams_and_respects_switching_guard()
    {
        // 1. Idle node returns NotUpgrading.
        let idle = fixture(true, Some(build("2.0.0", 'b')), 1000);
        assert!(matches!(
            idle.up.cancel("n_a", Some("u")).await,
            Err(UpgradeCancelError::NotUpgrading)
        ));

        // 2. Cancel during `staging`: DB -> abandoned, TransferBoard stream ended, Node told abandon.
        let (_dir, _store, _data, disc, up) =
            staging_fixture(Duration::from_secs(600), Duration::from_secs(20));
        up.look("n_a").await.unwrap();
        let op = up.start("n_a", "u", false).await.unwrap();
        steve_runtime::testkit::eventually_sync("upgrade_stage request recorded", || {
            disc.staged_ask.lock().unwrap().is_some()
        })
        .await;
        let _ask = disc.staged_ask.lock().unwrap().clone().unwrap();
        let boards = up.transfers();
        let mut rx = boards.open_http(&op, 0).expect("active staging transfer");

        assert_eq!(up.cancel("n_a", Some("u")).await.unwrap(), op);
        assert!(!boards.is_active(&op));
        assert!(
            rx.has_changed().is_err(),
            "finish_staging closes the watch sender"
        );
        assert!(
            *rx.borrow_and_update(),
            "finish_staging sends true before closing"
        );
        assert_eq!(*disc.phase.lock().unwrap(), "abandoned");

        // Waiting for background run() to exit confirms it never overwrites `abandoned`.
        steve_runtime::testkit::eventually(
            "cancelled upgrade remains abandoned after run exits",
            || async { up.row(&op).await.is_some_and(|r| r.phase == "abandoned") },
        )
        .await;
        let cancelled_row = up.row(&op).await.unwrap();
        assert_eq!(cancelled_row.phase, "abandoned");
        assert_eq!(cancelled_row.error, None);
        assert_eq!(cancelled_row.failure, None);

        // 3. Cancel during `draining`: releases fleet hold and abandons.
        let drain_f = fixture(true, Some(build("2.0.0", 'b')), 5_000);
        steve_store::testkit::hub::hub_fixtures::seed_node_commands(&drain_f.store).unwrap();
        drain_f.up.look("n_a").await.unwrap();
        let op_drain = drain_f.up.start("n_a", "u", false).await.unwrap();
        steve_runtime::testkit::eventually("upgrade enters draining phase", || async {
            drain_f
                .up
                .row(&op_drain)
                .await
                .is_some_and(|r| r.phase == "draining")
        })
        .await;
        assert_eq!(drain_f.up.row(&op_drain).await.unwrap().phase, "draining");
        assert_eq!(drain_f.fleet.holds.lock().unwrap().as_slice(), &[true]);
        assert_eq!(drain_f.up.cancel("n_a", Some("u")).await.unwrap(), op_drain);
        steve_runtime::testkit::eventually_sync("cancelling drain releases fleet hold", || {
            drain_f.fleet.holds.lock().unwrap().as_slice() == [true, false]
        })
        .await;
        assert_eq!(
            drain_f.fleet.holds.lock().unwrap().as_slice(),
            &[true, false],
            "cancelling drain releases fleet hold"
        );
        assert_eq!(drain_f.up.row(&op_drain).await.unwrap().phase, "abandoned");

        // 4. Cancel during `switching` is refused with AlreadySwitching.
        let r_sw = seed_row(
            "nup_switching_cancel",
            "2.0.0",
            &"b".repeat(40),
            "2.0.0",
            "switching",
            now() + 1,
        );
        drain_f
            .store
            .write(|tx| store_nodes::upgrade_insert(tx, &r_sw))
            .unwrap();
        assert!(matches!(
            drain_f.up.cancel("n_a", Some("u")).await,
            Err(UpgradeCancelError::AlreadySwitching)
        ));
    }

    #[tokio::test]
    async fn auto_retry_retries_staging_transfer_interruptions_up_to_three_times_and_stops() {
        let (_dir, store, _data, disc, up) =
            staging_fixture(Duration::from_secs(600), Duration::from_millis(5));
        store
            .write(|tx| store_nodes::set_upgrade_default(tx, "auto", 1))
            .unwrap();
        up.look("n_a").await.unwrap();
        let recorder =
            Arc::new(metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder());
        let handle = recorder.handle();

        // Attempt 1 failed in staging due to StageStall.
        let mut f1 = NodeUpgradeFailure::new(
            NodeUpgradeStep::Staging,
            NodeUpgradeFailureCode::StageStall,
            false,
        );
        f1.path = Some(NodeUpgradeTransferPath::Http);
        let mut r1 = seed_row("nup_ar_1", "2.0.0", &"b".repeat(40), "2.0.0", "failed", 10);
        r1.requested_by = NODE_UPGRADE_REQUESTER_HUB.into();
        r1.failure = Some(f1);
        store
            .write(|tx| store_nodes::upgrade_insert(tx, &r1))
            .unwrap();

        let node_row = store.read(|c| store_nodes::get(c, "n_a")).unwrap().unwrap();
        let v1 = up.view(
            &node_row,
            "auto",
            Some(&r1),
            None,
            &test_normal_snapshot(Some(TEST_LINK_GENERATION)),
            Some(1),
        );
        assert_eq!(v1["rate_limit_bps"], Value::Null);
        assert_eq!(v1["auto_retry"]["attempts"], 1);
        assert_eq!(v1["auto_retry"]["max_attempts"], 3);
        assert_eq!(v1["auto_retry"]["will_retry"], true);

        let wait_settled = |op: String| {
            let up = Arc::clone(&up);
            async move {
                steve_runtime::testkit::eventually("auto-retry attempt settles", || async {
                    up.row(&op)
                        .await
                        .is_some_and(|r| UPGRADE_DONE.contains(&r.phase.as_str()))
                })
                .await;
                up.row(&op).await.unwrap()
            }
        };

        // Sweep 1 -> starts Attempt 2, which ends with DownloadStall(StreamInterrupted) via Discovery.
        let mut f2 = NodeUpgradeFailure::new(
            NodeUpgradeStep::Staging,
            NodeUpgradeFailureCode::DownloadStall,
            false,
        );
        f2.path = Some(NodeUpgradeTransferPath::Http);
        f2.transient_error = Some(NodeUpgradeTransientError::StreamInterrupted);
        *disc.phase.lock().unwrap() = "failed".into();
        *disc.outcome_error.lock().unwrap() = Some("stream interrupted".into());
        *disc.outcome_failure.lock().unwrap() = Some(f2.clone());
        WithMetricsRecorder(Box::pin(up.sweep()), Arc::clone(&recorder)).await;
        let op2 = store
            .read(|c| store_nodes::upgrade_latest(c, "n_a"))
            .unwrap()
            .unwrap()
            .operation_id;
        assert_ne!(op2, "nup_ar_1");
        let r2 = wait_settled(op2.clone()).await;
        assert_eq!(r2.phase, "failed");
        disc.op_phases
            .lock()
            .unwrap()
            .insert(op2.clone(), "failed".into());
        assert_eq!(
            r2.failure.as_ref().map(|x| (&x.code, x.transient_error)),
            Some((
                &NodeUpgradeFailureCode::DownloadStall,
                Some(NodeUpgradeTransientError::StreamInterrupted)
            ))
        );

        // Sweep 2 -> starts Attempt 3 in `staging`, then settles through finish() under
        // WithMetricsRecorder with DownloadStall(ReadTimeout) to record the exhaustion counter.
        *disc.phase.lock().unwrap() = "staging".into();
        *disc.outcome_error.lock().unwrap() = None;
        *disc.outcome_failure.lock().unwrap() = None;
        WithMetricsRecorder(Box::pin(up.sweep()), Arc::clone(&recorder)).await;
        let op3 = store
            .read(|c| store_nodes::upgrade_latest(c, "n_a"))
            .unwrap()
            .unwrap()
            .operation_id;
        assert_ne!(op3, op2);
        steve_runtime::testkit::eventually("attempt 3 enters staging", || async {
            up.row(&op3).await.is_some_and(|r| r.phase == "staging")
        })
        .await;
        let mut f3 = NodeUpgradeFailure::new(
            NodeUpgradeStep::Staging,
            NodeUpgradeFailureCode::DownloadStall,
            false,
        );
        f3.path = Some(NodeUpgradeTransferPath::Http);
        f3.transient_error = Some(NodeUpgradeTransientError::ReadTimeout);
        WithMetricsRecorder(
            Box::pin(up.finish(
                &op3,
                "n_a",
                "2.0.0",
                &"b".repeat(40),
                "failed",
                Some("download stalled".into()),
                Some(&f3),
            )),
            Arc::clone(&recorder),
        )
        .await;
        disc.op_phases
            .lock()
            .unwrap()
            .insert(op3.clone(), "failed".into());
        *disc.phase.lock().unwrap() = "failed".into();
        *disc.outcome_error.lock().unwrap() = Some("download stalled".into());
        *disc.outcome_failure.lock().unwrap() = Some(f3);

        // Next sweep sees 3 attempts exhausted -> refuses 4th auto attempt.
        let count_before_4th = disc.stage_calls.load(Ordering::SeqCst);
        WithMetricsRecorder(Box::pin(up.sweep()), Arc::clone(&recorder)).await;
        assert_eq!(disc.stage_calls.load(Ordering::SeqCst), count_before_4th);
        let latest = store
            .read(|c| store_nodes::upgrade_latest(c, "n_a"))
            .unwrap()
            .unwrap();
        assert_eq!(latest.operation_id, op3);
        assert_eq!(latest.phase, "failed");
        assert_eq!(
            latest.failure.as_ref().map(|x| x.code),
            Some(NodeUpgradeFailureCode::DownloadStall)
        );
        let v3 = up.view(
            &node_row,
            "auto",
            Some(&latest),
            None,
            &test_normal_snapshot(Some(TEST_LINK_GENERATION)),
            Some(3),
        );
        assert_eq!(v3["auto_retry"]["attempts"], 3);
        assert_eq!(v3["auto_retry"]["will_retry"], false);

        let rendered = handle.render();
        assert!(
            rendered.contains("steve_hub_node_upgrade_auto_retries_total{outcome=\"started\"} 2"),
            "{rendered}"
        );
        assert!(
            rendered.contains("steve_hub_node_upgrade_auto_retries_total{outcome=\"exhausted\"} 1"),
            "{rendered}"
        );

        // Manual owner Retry still succeeds even after auto-retry budget is exhausted.
        *disc.phase.lock().unwrap() = "staged".into();
        *disc.outcome_error.lock().unwrap() = None;
        *disc.outcome_failure.lock().unwrap() = None;
        let manual_op = up.start("n_a", "u", false).await.unwrap();
        let manual_done = wait_settled(manual_op).await;
        assert_eq!(manual_done.phase, "succeeded");
    }

    #[tokio::test]
    async fn auto_retry_skips_non_transfer_failures_and_notify_policy() {
        let non_retryable: Vec<(&str, Option<NodeUpgradeFailure>)> = vec![
            (
                "failed",
                Some(NodeUpgradeFailure::new(
                    NodeUpgradeStep::Staging,
                    NodeUpgradeFailureCode::ChecksumMismatch,
                    false,
                )),
            ),
            (
                "failed",
                Some(NodeUpgradeFailure::new(
                    NodeUpgradeStep::Staging,
                    NodeUpgradeFailureCode::DownloadFailed,
                    false,
                )),
            ),
            (
                "failed",
                Some(NodeUpgradeFailure::new(
                    NodeUpgradeStep::Staging,
                    NodeUpgradeFailureCode::ClockSkew,
                    false,
                )),
            ),
            (
                "failed",
                Some(NodeUpgradeFailure::new(
                    NodeUpgradeStep::Staging,
                    NodeUpgradeFailureCode::AuthRefused,
                    false,
                )),
            ),
            (
                "failed",
                Some(NodeUpgradeFailure::new(
                    NodeUpgradeStep::Staging,
                    NodeUpgradeFailureCode::StageConflict,
                    false,
                )),
            ),
            ("failed", {
                let mut f = NodeUpgradeFailure::new(
                    NodeUpgradeStep::Staging,
                    NodeUpgradeFailureCode::DownloadStall,
                    false,
                );
                f.transient_error = Some(NodeUpgradeTransientError::TlsError);
                Some(f)
            }),
            (
                "failed",
                Some(NodeUpgradeFailure::new(
                    NodeUpgradeStep::Staging,
                    NodeUpgradeFailureCode::UnpackTimeout,
                    false,
                )),
            ),
            (
                "failed",
                Some(NodeUpgradeFailure::new(
                    NodeUpgradeStep::Draining,
                    NodeUpgradeFailureCode::DrainTimeout,
                    false,
                )),
            ),
            (
                "rolled_back",
                Some(NodeUpgradeFailure::new(
                    NodeUpgradeStep::Linking,
                    NodeUpgradeFailureCode::RolledBack,
                    true,
                )),
            ),
            ("abandoned", None),
        ];
        for (idx, (phase, failure)) in non_retryable.into_iter().enumerate() {
            let f = fixture(true, Some(build("2.0.0", 'b')), 1000);
            f.store
                .write(|tx| store_nodes::set_upgrade_default(tx, "auto", 1))
                .unwrap();
            let op = format!("nup_nr_{idx}");
            let mut row = seed_row(&op, "2.0.0", &"b".repeat(40), "2.0.0", phase, 10);
            row.failure = failure;
            f.store
                .write(|tx| store_nodes::upgrade_insert(tx, &row))
                .unwrap();
            f.up.sweep().await;
            assert_eq!(
                f.node.staged_upgrades().len(),
                0,
                "case {idx} ({phase}) must not auto-retry"
            );
        }

        // Notify policy never auto-retries even for StageStall.
        let notify_f = fixture(true, Some(build("2.0.0", 'b')), 1000);
        let mut stall_row = seed_row(
            "nup_notify",
            "2.0.0",
            &"b".repeat(40),
            "2.0.0",
            "failed",
            10,
        );
        stall_row.failure = Some(NodeUpgradeFailure::new(
            NodeUpgradeStep::Staging,
            NodeUpgradeFailureCode::StageStall,
            false,
        ));
        notify_f
            .store
            .write(|tx| store_nodes::upgrade_insert(tx, &stall_row))
            .unwrap();
        notify_f.up.sweep().await;
        assert_eq!(notify_f.node.staged_upgrades().len(), 0);
    }

    #[tokio::test]
    async fn cleanup_unused_bundles_removes_stale_preserves_live_pinned_and_emits_metrics() {
        let f = fixture(true, Some(build("2.0.0", 'b')), 1000);
        let dir = f.data.join("node-upgrades");
        let cache = dir.join("cache");
        std::fs::create_dir_all(&cache).unwrap();

        let unused_a_name = format!("{}.tar.gz", "a".repeat(64));
        let unused_b_name = format!("{}.tar.gz", "b".repeat(64));
        let live_name = format!("{}.tar.gz", "c".repeat(64));
        let pin_name = format!("{}.tar.gz", "d".repeat(64));
        let link_name = format!("{}.tar.gz", "e".repeat(64));
        std::fs::write(dir.join(&unused_a_name), vec![1u8; 100]).unwrap();
        std::fs::write(dir.join(&unused_b_name), vec![2u8; 250]).unwrap();
        std::fs::write(dir.join(&live_name), vec![3u8; 400]).unwrap();
        std::fs::write(dir.join(&pin_name), vec![4u8; 500]).unwrap();
        std::fs::write(cache.join("keep-cache.tar.gz"), b"cached").unwrap();
        std::fs::write(dir.join("not-a-hash.tar.gz"), b"other").unwrap();
        std::fs::write(dir.join(".partial.tmp"), b"tmp").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(cache.join("keep-cache.tar.gz"), dir.join(&link_name)).unwrap();

        let mut live_row = seed_row("nup_live", "2.0.0", &"c".repeat(40), "2.0.0", "staging", 10);
        live_row.file = dir.join(&live_name).display().to_string();
        live_row.sha256 = "c".repeat(64);
        f.store
            .write(|tx| store_nodes::upgrade_insert(tx, &live_row))
            .unwrap();

        let _pin = {
            let mut pins = f.up.in_flight_bundles.lock().unwrap();
            *pins.entry(pin_name.clone()).or_insert(0) += 1;
            BundlePin {
                name: pin_name.clone(),
                pins: Arc::clone(&f.up.in_flight_bundles),
            }
        };

        let recorder =
            Arc::new(metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder());
        let handle = recorder.handle();
        let report1 = WithMetricsRecorder(
            Box::pin(f.up.cleanup_unused_bundles(BundleCleanupTrigger::Sweep)),
            Arc::clone(&recorder),
        )
        .await;
        assert_eq!(report1.removed_files, 2);
        assert_eq!(report1.reclaimed_bytes, 350);
        assert_eq!(report1.kept_files, 2);
        assert_eq!(report1.errors, 0);

        assert!(!dir.join(&unused_a_name).exists());
        assert!(!dir.join(&unused_b_name).exists());
        assert!(dir.join(&live_name).exists(), "live row bundle must stay");
        assert!(dir.join(&pin_name).exists(), "pinned bundle must stay");
        assert!(cache.join("keep-cache.tar.gz").exists());
        assert!(dir.join("not-a-hash.tar.gz").exists());
        assert!(dir.join(".partial.tmp").exists());
        #[cfg(unix)]
        assert!(dir.join(&link_name).symlink_metadata().is_ok());

        let rendered = handle.render();
        assert!(
            rendered
                .contains("steve_hub_node_upgrade_bundle_cleanup_runs_total{trigger=\"sweep\"} 1"),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "steve_hub_node_upgrade_bundle_cleanup_removed_total{trigger=\"sweep\"} 2"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains("steve_hub_node_upgrade_bundle_cleanup_reclaimed_bytes_total 350"),
            "{rendered}"
        );

        // Once the live row completes, cleanup reclaims its bundle too (while pin stays).
        f.store
            .write(|tx| store_nodes::upgrade_phase(tx, "nup_live", "succeeded", None, None, 20))
            .unwrap();
        let report2 = WithMetricsRecorder(
            Box::pin(f.up.cleanup_unused_bundles(BundleCleanupTrigger::UpgradeFinished)),
            Arc::clone(&recorder),
        )
        .await;
        assert_eq!(report2.removed_files, 1);
        assert_eq!(report2.reclaimed_bytes, 400);
        assert!(!dir.join(&live_name).exists());
        assert!(dir.join(&pin_name).exists());
    }

    #[test]
    fn upgrade_http_limiter_scopes_verified_quota_by_endpoint_node_and_operation() {
        let clock = Arc::new(steve_runtime::FakeClock::new(0));
        let limiter = UpgradeHttpLimiter::with_clock(clock.clone());

        for _ in 0..identity::UPGRADE_HTTP_RATE_LIMIT_BURST {
            assert_eq!(
                limiter.check_verified(UpgradeHttpEndpoint::Archive, "n_a", "op_1"),
                Ok(())
            );
        }
        assert!(
            limiter
                .check_verified(UpgradeHttpEndpoint::Archive, "n_a", "op_1")
                .is_err()
        );
        assert_eq!(
            limiter.check_verified(UpgradeHttpEndpoint::Archive, "n_a", "op_2"),
            Ok(())
        );
        assert_eq!(
            limiter.check_verified(UpgradeHttpEndpoint::Archive, "n_b", "op_1"),
            Ok(())
        );
        assert_eq!(
            limiter.check_verified(UpgradeHttpEndpoint::Progress, "n_a", "op_1"),
            Ok(())
        );

        clock.advance(identity::UPGRADE_HTTP_RATE_LIMIT_PER.as_millis() as i64 - 1);
        assert!(
            limiter
                .check_verified(UpgradeHttpEndpoint::Archive, "n_a", "op_1")
                .is_err()
        );
        clock.advance(1);
        assert_eq!(
            limiter.check_verified(UpgradeHttpEndpoint::Archive, "n_a", "op_1"),
            Ok(())
        );
    }

    #[tokio::test]
    async fn upgrade_http_gate_and_rate_limit_emit_closed_stage_metrics_and_headers() {
        let recorder =
            Arc::new(metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder());
        let handle = recorder.handle();

        for ep in [UpgradeHttpEndpoint::Archive, UpgradeHttpEndpoint::Progress] {
            let inactive = metrics::with_local_recorder(&*recorder, || ep.inactive_operation());
            let verified_409 = metrics::with_local_recorder(&*recorder, || ep.not_staging());
            assert_eq!(inactive.status(), StatusCode::CONFLICT);
            assert_eq!(verified_409.status(), StatusCode::CONFLICT);
            assert_eq!(
                inactive.headers().get(axum::http::header::CONTENT_TYPE),
                verified_409.headers().get(axum::http::header::CONTENT_TYPE),
            );
            let inactive_body = axum::body::to_bytes(inactive.into_body(), 1024)
                .await
                .unwrap();
            let verified_body = axum::body::to_bytes(verified_409.into_body(), 1024)
                .await
                .unwrap();
            assert_eq!(inactive_body, verified_body);

            metrics::with_local_recorder(&*recorder, || {
                let small_wait = ep.rate_limited(Duration::from_millis(20));
                assert_eq!(small_wait.status(), StatusCode::TOO_MANY_REQUESTS);
                assert_eq!(small_wait.headers().get(RETRY_AFTER).unwrap(), "1");

                let multi_wait = ep.rate_limited(Duration::from_millis(9_100));
                assert_eq!(multi_wait.status(), StatusCode::TOO_MANY_REQUESTS);
                assert_eq!(multi_wait.headers().get(RETRY_AFTER).unwrap(), "10");
            });
        }

        let text = handle.render();
        let count_metric = |prefix: &str, l1: &str, l2: &str| -> u64 {
            text.lines()
                .find_map(|l| {
                    (l.starts_with(prefix) && l.contains(l1) && l.contains(l2))
                        .then(|| l.split_whitespace().last()?.parse().ok())
                        .flatten()
                })
                .unwrap_or(0)
        };
        for endpoint in ["archive", "progress"] {
            assert_eq!(
                count_metric(
                    "steve_hub_node_upgrade_http_rate_limited_total{",
                    &format!("endpoint=\"{endpoint}\""),
                    "stage=\"inactive_operation\"",
                ),
                1,
                "missing endpoint={endpoint} stage=inactive_operation:\n{text}"
            );
            assert_eq!(
                count_metric(
                    "steve_hub_node_upgrade_http_rate_limited_total{",
                    &format!("endpoint=\"{endpoint}\""),
                    "stage=\"verified_node\"",
                ),
                2,
                "missing endpoint={endpoint} stage=verified_node:\n{text}"
            );
        }
        assert_eq!(
            count_metric(
                "steve_hub_node_upgrade_http_requests_total{",
                "status=\"409\"",
                "reason=\"not_staging\"",
            ),
            2,
            "\n{text}"
        );
        assert_eq!(
            count_metric(
                "steve_hub_node_upgrade_progress_reports_total{",
                "status=\"409\"",
                "reason=\"not_staging\"",
            ),
            2,
            "\n{text}"
        );
        assert_eq!(
            count_metric(
                "steve_hub_node_upgrade_http_requests_total{",
                "status=\"429\"",
                "reason=\"rate_limit\"",
            ),
            2,
            "\n{text}"
        );
        assert_eq!(
            count_metric(
                "steve_hub_node_upgrade_progress_reports_total{",
                "status=\"429\"",
                "reason=\"rate_limit\"",
            ),
            2,
            "\n{text}"
        );
    }

    #[tokio::test]
    async fn wait_for_cancel_stays_pending_when_sender_drops_without_true() {
        let (tx, mut rx) = tokio::sync::watch::channel(false);
        drop(tx);
        assert!(
            tokio::time::timeout(Duration::from_millis(30), wait_for_cancel(&mut rx))
                .await
                .is_err(),
            "dropping watch Sender must not wake wait_for_cancel in a hot loop"
        );

        let (tx2, mut rx2) = tokio::sync::watch::channel(false);
        tx2.send(true).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(30), wait_for_cancel(&mut rx2))
                .await
                .is_ok(),
            "sending true must wake wait_for_cancel immediately"
        );
    }

    #[tokio::test]
    async fn lost_abandon_from_cancel_and_drain_timeout_reconciles_on_sweep_and_unblocks_next_upgrade()
     {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct ReconcileDiscovery {
            base: Arc<FakeNode>,
            node_phase: Mutex<String>,
            fail_next_abandon: AtomicBool,
            status_calls: AtomicUsize,
            abandon_calls: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl Discovery for ReconcileDiscovery {
            async fn history(&self, page: PageRequest) -> ApiResult<Page<HistoryEntry>> {
                self.base.history(page).await
            }
            async fn import_history(&self, c: Command<HistoryImport>) -> ApiResult<Receipt> {
                self.base.import_history(c).await
            }
            async fn import_page(
                &self,
                import: OperationId,
                page: PageRequest,
            ) -> ApiResult<ImportedPage> {
                self.base.import_page(import, page).await
            }
            async fn locate(&self, source: HistoryRef) -> ApiResult<HistoryLocation> {
                self.base.locate(source).await
            }
            async fn set_session_capacity(&self, sessions: u32) -> ApiResult<()> {
                self.base.set_session_capacity(sessions).await
            }
            async fn probe(&self, fresh: bool) -> ApiResult<Capabilities> {
                self.base.probe(fresh).await
            }
            async fn probe_build(&self) -> ApiResult<upgrade_v1::ProbeBuildResponse> {
                self.base.probe_build().await
            }
            async fn upgrade_stage(&self, upgrade: NodeUpgrade) -> ApiResult<NodeUpgradeState> {
                let mut cur = self.node_phase.lock().unwrap();
                assert_ne!(
                    *cur, "staged",
                    "stale staged state must be reconciled before staging next upgrade"
                );
                *cur = "staging".into();
                Ok(NodeUpgradeState {
                    operation: upgrade.operation,
                    phase: "staging".into(),
                    version: upgrade.build.version,
                    previous: Some("1.0.0".into()),
                    error: None,
                    failure: None,
                    updated: Timestamp(1),
                })
            }
            async fn upgrade_switch(&self, s: UpgradeSwitch) -> ApiResult<NodeUpgradeState> {
                if s.abandon {
                    self.abandon_calls.fetch_add(1, Ordering::SeqCst);
                    if self.fail_next_abandon.swap(false, Ordering::SeqCst) {
                        return Err(Error::new(Code::Unavailable, "node link dropped"));
                    }
                    let mut cur = self.node_phase.lock().unwrap();
                    *cur = "abandoned".into();
                    return Ok(NodeUpgradeState {
                        operation: s.operation,
                        phase: "abandoned".into(),
                        version: "2.0.0".into(),
                        previous: Some("1.0.0".into()),
                        error: None,
                        failure: None,
                        updated: Timestamp(1),
                    });
                }
                self.base.set_build(Some(build("2.0.0", 'b')));
                *self.node_phase.lock().unwrap() = "succeeded".into();
                Ok(NodeUpgradeState {
                    operation: s.operation,
                    phase: "succeeded".into(),
                    version: "2.0.0".into(),
                    previous: Some("1.0.0".into()),
                    error: None,
                    failure: None,
                    updated: Timestamp(1),
                })
            }
            async fn upgrade_status(&self, op: OperationId) -> ApiResult<NodeUpgradeState> {
                self.status_calls.fetch_add(1, Ordering::SeqCst);
                Ok(NodeUpgradeState {
                    operation: op,
                    phase: self.node_phase.lock().unwrap().clone(),
                    version: "2.0.0".into(),
                    previous: Some("1.0.0".into()),
                    error: None,
                    failure: None,
                    updated: Timestamp(1),
                })
            }
        }

        struct ReconcileFleet {
            disc: Arc<ReconcileDiscovery>,
            transfers: Arc<super::super::transfer::TransferBoard>,
        }
        impl Fleet for ReconcileFleet {
            fn discovery(&self, _: &NodeId) -> Arc<dyn Discovery> {
                self.disc.clone()
            }
            fn link_snapshot(&self, _: &str) -> super::super::LinkSnapshot {
                test_normal_snapshot(Some(TEST_LINK_GENERATION))
            }
            fn hold(&self, _: &str, _: bool) {}
            fn upgrade_transfers(&self) -> Option<Arc<super::super::transfer::TransferBoard>> {
                Some(self.transfers.clone())
            }
        }

        // Case 1: `cancel()` loses abandon RPC (`Unavailable`), leaving Node in `staged` on
        // `notify` policy. `sweep()` reconciles it once and unblocks a subsequent `start()`.
        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        steve_store::testkit::hub::hub_fixtures::seed_nodes(&store).unwrap();
        let release = dir.path().join("release");
        std::fs::create_dir_all(release.join("bin")).unwrap();
        let hub = build("2.0.0", 'b');
        std::fs::write(
            release.join("release.json"),
            json!({"format_version":1,"version":hub.version,"commit":hub.commit}).to_string(),
        )
        .unwrap();
        std::fs::write(release.join("bin/steve-node"), vec![0x5au8; 4096]).unwrap();
        std::fs::write(release.join("bin/steve"), b"cli\n").unwrap();

        let base = FakeNode::new("n_a");
        base.set_upgradable(true);
        base.set_build(Some(build("1.0.0", 'a')));
        let disc = Arc::new(ReconcileDiscovery {
            base,
            node_phase: Mutex::new("staged".into()),
            fail_next_abandon: AtomicBool::new(true),
            status_calls: AtomicUsize::new(0),
            abandon_calls: AtomicUsize::new(0),
        });
        let fleet = Arc::new(ReconcileFleet {
            disc: disc.clone(),
            transfers: Arc::new(super::super::transfer::TransferBoard::default()),
        });
        let timing = Timing {
            poll: Duration::from_millis(10),
            stage_stall: Duration::from_secs(5),
            drain: Duration::from_millis(40),
            health: Duration::from_secs(1),
            probe: BUILD_PROBE_TIMEOUT,
        };
        let up = Upgrades::with(
            store.clone(),
            dir.path().join("data"),
            fleet,
            timing,
            Some(hub),
            Some(release),
        );
        let row_staged = seed_row(
            "nup_lost_cancel",
            "2.0.0",
            &"b".repeat(40),
            "1.0.0",
            "draining",
            10,
        );
        store
            .write(|tx| {
                store_nodes::set_upgrade_default(tx, "notify", 1)?;
                store_nodes::upgrade_insert(tx, &row_staged)?;
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();

        let recorder =
            Arc::new(metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder());
        let handle = recorder.handle();

        // Cancel marks DB abandoned with cancelled_from=draining, while initial abandon fails.
        assert_eq!(
            WithMetricsRecorder(Box::pin(up.cancel("n_a", Some("u"))), Arc::clone(&recorder))
                .await
                .unwrap(),
            "nup_lost_cancel"
        );
        let cancel_rendered = handle.render();
        assert!(
            cancel_rendered.lines().any(|line| {
                line.starts_with("steve_hub_node_upgrade_abandon_rpc_total{")
                    && line.contains("site=\"cancel\"")
                    && line.contains("outcome=\"error\"")
                    && line.ends_with(" 1")
            }),
            "{cancel_rendered}"
        );
        let after_cancel = up.row("nup_lost_cancel").await.unwrap();
        assert_eq!(after_cancel.phase, "abandoned");
        assert_eq!(after_cancel.cancelled_from.as_deref(), Some("draining"));
        assert_eq!(disc.node_phase.lock().unwrap().as_str(), "staged");

        // Sweep 1 reconciles lost abandon even under `notify` policy.
        WithMetricsRecorder(Box::pin(up.sweep()), Arc::clone(&recorder)).await;
        assert_eq!(disc.node_phase.lock().unwrap().as_str(), "abandoned");
        assert_eq!(disc.status_calls.load(Ordering::SeqCst), 1);
        assert_eq!(disc.abandon_calls.load(Ordering::SeqCst), 2);
        let rendered = handle.render();
        assert!(
            rendered.contains(
                "steve_hub_node_upgrade_abandon_reconcile_total{outcome=\"abandoned\"} 1"
            ),
            "{rendered}"
        );

        // Sweep 2 hits reconciled_abandons cache with zero extra status or abandon RPCs.
        WithMetricsRecorder(Box::pin(up.sweep()), Arc::clone(&recorder)).await;
        assert_eq!(disc.status_calls.load(Ordering::SeqCst), 1);
        assert_eq!(disc.abandon_calls.load(Ordering::SeqCst), 2);

        // Starting a new upgrade now proceeds past stage without hitting a stuck `staged` state.
        up.look("n_a").await.unwrap();
        let next_op = up.start("n_a", "u", false).await.unwrap();
        steve_runtime::testkit::eventually("next upgrade enters staging", || async {
            up.row(&next_op).await.is_some_and(|r| r.phase == "staging")
        })
        .await;
        *disc.node_phase.lock().unwrap() = "staged".into();
        steve_runtime::testkit::eventually("next upgrade settles", || async {
            up.row(&next_op)
                .await
                .is_some_and(|r| UPGRADE_DONE.contains(&r.phase.as_str()))
        })
        .await;
        let next_done = up.row(&next_op).await.unwrap();
        assert_eq!(next_done.phase, "succeeded", "{:?}", next_done.error);

        // Case 2: Live `drain` timeout loses its initial abandon (`Unavailable`) and reconciles on sweep.
        steve_store::testkit::hub::hub_fixtures::seed_node_commands(&store).unwrap();
        disc.base.set_build(Some(build("1.0.0", 'a')));
        *disc.node_phase.lock().unwrap() = "abandoned".into();
        disc.fail_next_abandon.store(true, Ordering::SeqCst);
        disc.status_calls.store(0, Ordering::SeqCst);
        disc.abandon_calls.store(0, Ordering::SeqCst);

        up.look("n_a").await.unwrap();
        let drain_op = up.start("n_a", "u", false).await.unwrap();
        steve_runtime::testkit::eventually("drain case enters staging", || async {
            up.row(&drain_op)
                .await
                .is_some_and(|r| r.phase == "staging")
        })
        .await;
        *disc.node_phase.lock().unwrap() = "staged".into();
        steve_runtime::testkit::eventually("drain case settles", || async {
            up.row(&drain_op)
                .await
                .is_some_and(|r| UPGRADE_DONE.contains(&r.phase.as_str()))
        })
        .await;
        let drain_row = up.row(&drain_op).await.unwrap();
        assert_eq!(drain_row.phase, "failed");
        assert_eq!(
            drain_row.failure.as_ref().map(|f| f.code),
            Some(NodeUpgradeFailureCode::DrainTimeout)
        );
        // Initial abandon failed inside drive(), leaving Node in `staged`.
        assert_eq!(disc.node_phase.lock().unwrap().as_str(), "staged");
        assert_eq!(disc.abandon_calls.load(Ordering::SeqCst), 1);

        disc.status_calls.store(0, Ordering::SeqCst);
        WithMetricsRecorder(Box::pin(up.sweep()), Arc::clone(&recorder)).await;
        assert_eq!(disc.node_phase.lock().unwrap().as_str(), "abandoned");
        assert_eq!(disc.status_calls.load(Ordering::SeqCst), 1);
        assert_eq!(disc.abandon_calls.load(Ordering::SeqCst), 2);

        // Case 3: `unknown` row from Hub restart (`HubRestartedUnknown`, step `Draining`) still reconciles
        // a stranded `staged` Node on sweep and hits cache on the second sweep.
        let mut row_unknown = seed_row(
            "nup_unknown_reconcile",
            "2.0.0",
            &"b".repeat(40),
            "1.0.0",
            "unknown",
            now() + 10,
        );
        row_unknown.failure = Some(NodeUpgradeFailure::new(
            NodeUpgradeStep::Draining,
            NodeUpgradeFailureCode::HubRestartedUnknown,
            false,
        ));
        store
            .write(|tx| store_nodes::upgrade_insert(tx, &row_unknown))
            .unwrap();
        *disc.node_phase.lock().unwrap() = "staged".into();
        disc.fail_next_abandon.store(false, Ordering::SeqCst);
        disc.status_calls.store(0, Ordering::SeqCst);
        disc.abandon_calls.store(0, Ordering::SeqCst);
        WithMetricsRecorder(Box::pin(up.sweep()), Arc::clone(&recorder)).await;
        assert_eq!(disc.node_phase.lock().unwrap().as_str(), "abandoned");
        assert_eq!(disc.status_calls.load(Ordering::SeqCst), 1);
        assert_eq!(disc.abandon_calls.load(Ordering::SeqCst), 1);
        WithMetricsRecorder(Box::pin(up.sweep()), Arc::clone(&recorder)).await;
        assert_eq!(disc.status_calls.load(Ordering::SeqCst), 1);
        assert_eq!(disc.abandon_calls.load(Ordering::SeqCst), 1);

        // Case 4: `failed` row from a `switching` phase-write error (`Unknown`) also reconciles
        // a stranded `staged` Node on sweep and hits cache on the second sweep.
        let mut row_switch_err = seed_row(
            "nup_switch_write_err_reconcile",
            "2.0.0",
            &"b".repeat(40),
            "1.0.0",
            "failed",
            now() + 20,
        );
        row_switch_err.failure = Some(NodeUpgradeFailure::new(
            NodeUpgradeStep::Switching,
            NodeUpgradeFailureCode::Unknown,
            false,
        ));
        store
            .write(|tx| store_nodes::upgrade_insert(tx, &row_switch_err))
            .unwrap();
        *disc.node_phase.lock().unwrap() = "staged".into();
        disc.status_calls.store(0, Ordering::SeqCst);
        disc.abandon_calls.store(0, Ordering::SeqCst);
        WithMetricsRecorder(Box::pin(up.sweep()), Arc::clone(&recorder)).await;
        assert_eq!(disc.node_phase.lock().unwrap().as_str(), "abandoned");
        assert_eq!(disc.status_calls.load(Ordering::SeqCst), 1);
        assert_eq!(disc.abandon_calls.load(Ordering::SeqCst), 1);
        WithMetricsRecorder(Box::pin(up.sweep()), Arc::clone(&recorder)).await;
        assert_eq!(disc.status_calls.load(Ordering::SeqCst), 1);
        assert_eq!(disc.abandon_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn offline_look_returns_none_and_start_refuses_without_inserting_row() {
        struct ToggleFleet {
            node: Arc<FakeNode>,
            snap: Mutex<super::super::LinkSnapshot>,
        }

        impl Fleet for ToggleFleet {
            fn discovery(&self, _: &NodeId) -> Arc<dyn Discovery> {
                self.node.clone()
            }
            fn link_snapshot(&self, _: &str) -> super::super::LinkSnapshot {
                self.snap.lock().unwrap().clone()
            }
            fn hold(&self, _: &str, _: bool) {}
        }

        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        steve_store::testkit::hub::hub_fixtures::seed_nodes(&store).unwrap();

        let base = FakeNode::new("n_a");
        base.set_upgradable(true);
        base.set_build(Some(build("1.0.0", 'a')));

        let fleet = Arc::new(ToggleFleet {
            node: base,
            snap: Mutex::new(test_normal_snapshot(Some(1))),
        });
        let up = Upgrades::with(
            store.clone(),
            dir.path().to_path_buf(),
            fleet.clone(),
            Timing::from_vars(|_| None),
            Some(build("2.0.0", 'b')),
            None,
        );

        assert_eq!(up.look("n_a").await.expect("gen-1 seen").generation, 1);

        // Detach the link while keeping gen-1 `seen` cached.
        *fleet.snap.lock().unwrap() = super::super::LinkSnapshot::offline();
        assert!(up.look("n_a").await.is_none());
        assert_eq!(
            up.start("n_a", "u", false).await.unwrap_err(),
            UpgradeStartError::Offline
        );
        assert!(
            store
                .read(|c| store_nodes::upgrade_latest(c, "n_a"))
                .unwrap()
                .is_none(),
            "offline start must not insert an upgrade row"
        );
    }

    struct BlockedProbeFixture {
        _dir: tempfile::TempDir,
        generation: Arc<std::sync::atomic::AtomicU64>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        up: Arc<Upgrades>,
        store: Store,
    }

    fn blocked_probe_fixture() -> BlockedProbeFixture {
        use std::sync::atomic::{AtomicU64, Ordering};
        use tokio::sync::Notify;

        struct BlockingBuildDiscovery {
            base: Arc<FakeNode>,
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }

        #[async_trait::async_trait]
        impl Discovery for BlockingBuildDiscovery {
            async fn history(&self, page: PageRequest) -> ApiResult<Page<HistoryEntry>> {
                self.base.history(page).await
            }
            async fn import_history(&self, c: Command<HistoryImport>) -> ApiResult<Receipt> {
                self.base.import_history(c).await
            }
            async fn import_page(
                &self,
                import: OperationId,
                page: PageRequest,
            ) -> ApiResult<ImportedPage> {
                self.base.import_page(import, page).await
            }
            async fn locate(&self, source: HistoryRef) -> ApiResult<HistoryLocation> {
                self.base.locate(source).await
            }
            async fn set_session_capacity(&self, sessions: u32) -> ApiResult<()> {
                self.base.set_session_capacity(sessions).await
            }
            async fn probe(&self, fresh: bool) -> ApiResult<Capabilities> {
                self.base.probe(fresh).await
            }
            async fn probe_build(&self) -> ApiResult<upgrade_v1::ProbeBuildResponse> {
                self.entered.notify_one();
                self.release.notified().await;
                self.base.probe_build().await
            }
        }

        struct SwitchingFleet {
            discovery: Arc<BlockingBuildDiscovery>,
            generation: Arc<AtomicU64>,
        }

        impl Fleet for SwitchingFleet {
            fn discovery(&self, _: &NodeId) -> Arc<dyn Discovery> {
                self.discovery.clone()
            }
            fn link_snapshot(&self, _: &str) -> super::super::LinkSnapshot {
                let g = self.generation.load(Ordering::SeqCst);
                test_normal_snapshot((g > 0).then_some(g))
            }
            fn hold(&self, _: &str, _: bool) {}
        }

        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        steve_store::testkit::hub::hub_fixtures::seed_nodes(&store).unwrap();

        let base = FakeNode::new("n_a");
        base.set_upgradable(true);
        base.set_build(Some(build("1.0.0", 'a')));

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let generation = Arc::new(AtomicU64::new(1));
        let fleet = Arc::new(SwitchingFleet {
            discovery: Arc::new(BlockingBuildDiscovery {
                base,
                entered: entered.clone(),
                release: release.clone(),
            }),
            generation: generation.clone(),
        });
        let up = Upgrades::with(
            store.clone(),
            dir.path().to_path_buf(),
            fleet,
            Timing::from_vars(|_| None),
            Some(build("2.0.0", 'b')),
            None,
        );
        BlockedProbeFixture {
            _dir: dir,
            generation,
            entered,
            release,
            up,
            store,
        }
    }

    #[tokio::test]
    async fn start_refuses_offline_when_link_generation_changes_mid_probe() {
        use std::sync::atomic::Ordering;
        let f = blocked_probe_fixture();

        let task = {
            let up = f.up.clone();
            tokio::spawn(async move { up.start("n_a", "u", false).await })
        };
        f.entered.notified().await;
        // Link generation rotates while `start`'s gen-1 probe is in flight.
        f.generation.store(2, Ordering::SeqCst);
        f.release.notify_one();
        assert_eq!(task.await.unwrap().unwrap_err(), UpgradeStartError::Offline);
        assert!(
            f.store
                .read(|c| store_nodes::upgrade_latest(c, "n_a"))
                .unwrap()
                .is_none(),
            "mid-probe generation switch must not insert an upgrade row"
        );
    }

    #[test]
    fn stale_generation_build_probes_record_stale_metric_not_ok() {
        use std::sync::atomic::Ordering;
        let f = blocked_probe_fixture();

        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                // Drop path 1: link generation changes before committing gen-1 probe.
                let task1 = {
                    let up = f.up.clone();
                    tokio::spawn(async move { up.look("n_a").await })
                };
                f.entered.notified().await;
                f.generation.store(2, Ordering::SeqCst);
                f.release.notify_one();
                assert!(task1.await.unwrap().is_none());

                // Drop path 2: `seen` already records generation 2 before gen-1 probe commits.
                f.generation.store(1, Ordering::SeqCst);
                let task2 = {
                    let up = f.up.clone();
                    tokio::spawn(async move { up.look("n_a").await })
                };
                f.entered.notified().await;
                f.up.seen.lock().unwrap().insert(
                    "n_a".into(),
                    Seen {
                        generation: 2,
                        upgradable: true,
                        build: Some(build("2.0.0", 'b')),
                        at: now(),
                    },
                );
                f.release.notify_one();
                assert!(task2.await.unwrap().is_none());
            });
        });

        let rendered = handle.render();
        let count_for = |outcome: &str| -> u64 {
            rendered
                .lines()
                .filter(|line| {
                    line.starts_with("steve_node_probes_total{")
                        && line.contains("node=\"n_a\"")
                        && line.contains("kind=\"build\"")
                        && line.contains(&format!("outcome=\"{outcome}\""))
                })
                .filter_map(|line| line.split_whitespace().last()?.parse::<u64>().ok())
                .sum()
        };
        assert_eq!(count_for("stale_generation"), 2, "\n{rendered}");
        assert_eq!(count_for("ok"), 0, "\n{rendered}");
    }

    #[test]
    fn assess_returns_typed_variants_and_codes() {
        let dev = fixture(true, None, 1000);
        assert_eq!(dev.up.assess(None), UpgradeAssessment::HubDevBuild);
        assert!(!UpgradeAssessment::HubDevBuild.can_upgrade());
        assert_eq!(UpgradeAssessment::HubDevBuild.as_code(), "hub_dev_build");

        let rel = fixture(true, Some(build("2.0.0", 'b')), 1000);
        assert_eq!(rel.up.assess(None), UpgradeAssessment::Unknown);
        let no_build = Seen {
            generation: 1,
            upgradable: true,
            build: None,
            at: 1,
        };
        assert_eq!(rel.up.assess(Some(&no_build)), UpgradeAssessment::Unknown);
        assert!(!UpgradeAssessment::Unknown.can_upgrade());
        assert_eq!(UpgradeAssessment::Unknown.as_code(), "unknown");

        let not_upgradable = Seen {
            generation: 1,
            upgradable: false,
            build: Some(build("1.0.0", 'a')),
            at: 1,
        };
        assert_eq!(
            rel.up.assess(Some(&not_upgradable)),
            UpgradeAssessment::Manual
        );
        let newer_node = Seen {
            generation: 1,
            upgradable: true,
            build: Some(build("3.0.0", 'c')),
            at: 1,
        };
        assert_eq!(rel.up.assess(Some(&newer_node)), UpgradeAssessment::Manual);
        assert!(!UpgradeAssessment::Manual.can_upgrade());
        assert_eq!(UpgradeAssessment::Manual.as_code(), "manual");

        let current = Seen {
            generation: 1,
            upgradable: true,
            build: Some(build("2.0.0", 'b')),
            at: 1,
        };
        assert_eq!(rel.up.assess(Some(&current)), UpgradeAssessment::Current);
        assert!(!UpgradeAssessment::Current.can_upgrade());
        assert_eq!(UpgradeAssessment::Current.as_code(), "current");

        let outdated = Seen {
            generation: 1,
            upgradable: true,
            build: Some(build("1.0.0", 'a')),
            at: 1,
        };
        assert_eq!(rel.up.assess(Some(&outdated)), UpgradeAssessment::Outdated);
        assert!(UpgradeAssessment::Outdated.can_upgrade());
        assert_eq!(UpgradeAssessment::Outdated.as_code(), "outdated");
    }
}
