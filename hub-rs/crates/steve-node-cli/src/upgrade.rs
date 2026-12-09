//! Upgrades the Hub asks of a Node installed as a service (`steve node install`, a release bundle
//! under `<home>/releases`).
//!
//! 1. `stage` ([`NodeUpgrade`]): the archive comes from the paired Hub over signed HTTP
//!    (`GET /node/upgrades/{op}` with `Range` resume and `If-Range` / `ETag` verification, via
//!    tailcat when paired over tailcat), streamed into `<home>/releases/.partial-<sha256>`.
//!    Its size and SHA256 are checked, it is unpacked (plain files and directories only), and both
//!    `bin/steve-node` and `bin/steve --build-info` must match the offered build. It is kept beside
//!    the current release as `<home>/releases/<version>`; nothing switches yet.
//! 2. `switch` ([`UpgradeSwitch`]): refused while the Node runs work, unless forced. A helper
//!    (`steve-node upgrade-switch <op>`, outside the service's process group and systemd unit)
//!    selects the new release through `steve node update` and waits for it to link ([`note_linked`]).
//!    The macOS boot supervisor restarts its own child. On Linux the helper stops and starts
//!    the systemd job. If the new child fails to link, the helper selects the previous release.
//!
//! Every step is written to `<home>/updates/node/<op>.json` before it is taken; asking again
//! answers what is written, never runs a step twice.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use steve_node::{LocalNode, Upgrader};
use steve_node_api::*;
use steve_node_wire::identity::{self, Identity};

use crate::config::{Home, loopback_plaintext_allowed};

/// Where the upgrade records are, under the Node's home.
pub const DIR: &str = "updates/node";
/// The largest archive a Node takes.
const ARCHIVE_MAX: u64 = 512 * 1024 * 1024;
/// The most an archive may unpack to.
const UNPACKED_MAX: u64 = 2 * 1024 * 1024 * 1024;
/// Initial exponential backoff delay between transient download reconnects.
const BACKOFF_INITIAL: Duration = Duration::from_secs(2);
/// Maximum exponential backoff delay between transient download reconnects; kept well below
/// [`identity::UPGRADE_STAGE_STALL`] even when added to [`crate::dial::DOWNLOAD_READ_TIMEOUT`].
pub(crate) const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// Read buffer size when re-hashing an existing `.partial-<sha256>` file before resuming.
const PARTIAL_HASH_BUF_BYTES: usize = 256 * 1024;
/// Maximum response body size inspected for a structured [`identity::UpgradeHttpRefusal`] JSON
/// payload on `403`.
const CLOCK_SKEW_BODY_MAX_BYTES: usize = 512;
/// Maximum byte length persisted in `error` and `failure.detail` so records fit every frame budget.
const MAX_PERSISTED_ERROR_BYTES: usize = 2048;
/// A helper that never finished leaves its record behind: past this (on top of the health time),
/// the next start of the Node settles it from what it runs.
const STRANDED: i64 = 10 * 60 * 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    state: NodeUpgradeState,
    request: NodeUpgrade,
    /// The staged release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    release: Option<PathBuf>,
    /// The release the service ran when the switch began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_release: Option<PathBuf>,
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn err(code: Code, m: impl Into<String>) -> Error {
    Error::new(code, m)
}

/// This binary's release identity; `None` for a development build, which is never upgraded.
pub fn own_build() -> Option<BuildIdentity> {
    Some(BuildIdentity {
        version: option_env!("STEVE_BUILD_VERSION")?.into(),
        commit: option_env!("STEVE_BUILD_COMMIT")?.into(),
        target: env!("STEVE_BUILD_TARGET").into(),
    })
}

/// An upgrade's operation names its record file: letters, digits, `_` and `-` only.
fn op_name(op: &OperationId) -> ApiResult<&str> {
    let s = op.as_str();
    if s.is_empty()
        || s.len() > 96
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(err(Code::Invalid, "bad upgrade operation id"));
    }
    Ok(s)
}

fn record_path(home: &Path, op: &str) -> PathBuf {
    home.join(DIR).join(format!("{op}.json"))
}

fn load(home: &Path, op: &str) -> std::io::Result<Option<Record>> {
    match std::fs::read(record_path(home, op)) {
        Ok(b) => serde_json::from_slice(&b)
            .map(Some)
            .map_err(std::io::Error::other),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn save(home: &Path, r: &Record) -> std::io::Result<()> {
    let dir = home.join(DIR);
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let path = record_path(home, r.state.operation.as_str());
    let tmp = path.with_extension("json.tmp");
    {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(r).map_err(std::io::Error::other)?)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, &path)?;
    std::fs::File::open(&dir)?.sync_all()
}

fn records(home: &Path) -> Vec<Record> {
    let Ok(dir) = std::fs::read_dir(home.join(DIR)) else {
        return vec![];
    };
    dir.filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
        .collect()
}

fn clip_utf8(mut s: String, limit: usize) -> String {
    let mut end = s.len().min(limit);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s
}

fn duration_ms_u64(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn set_phase(
    home: &Path,
    r: &mut Record,
    phase: &str,
    error: Option<String>,
    failure: Option<NodeUpgradeFailure>,
) {
    r.state.phase = phase.into();
    r.state.error = error.map(|e| clip_utf8(e, MAX_PERSISTED_ERROR_BYTES));
    r.state.failure = failure.map(|mut f| {
        f.detail = f.detail.map(|d| clip_utf8(d, MAX_PERSISTED_ERROR_BYTES));
        f
    });
    r.state.updated = Timestamp(now());
    if let Err(e) = save(home, r) {
        tracing::error!(
            "node upgrade {}: writing {phase}: {e}",
            r.state.operation.as_str()
        );
    }
}

/// The new Node linked to its Hub: a switch to this very build is through ([`run_switch`] then
/// calls it done). Called on every link; nothing to do almost always.
pub fn note_linked(home: &Path) {
    let Some(me) = own_build() else { return };
    for mut r in records(home) {
        if r.state.phase == "switching" && r.request.build == me {
            set_phase(home, &mut r, "linked", None, None);
        }
    }
}

/// A Node installed as a service from a release bundle, running from the release its service
/// record names, can be upgraded by its Hub.
pub struct ServiceUpgrader {
    home: PathBuf,
    build: BuildIdentity,
    release: PathBuf,
    lock: Arc<tokio::sync::Mutex<()>>,
    staging_cancels: Arc<Mutex<HashMap<String, tokio::sync::watch::Sender<bool>>>>,
}

impl ServiceUpgrader {
    /// `None` when this process is not the service's (run by hand, a development build, another
    /// release than the installed one).
    pub fn detect(home: &Path) -> Option<Arc<ServiceUpgrader>> {
        let build = own_build()?;
        let release = service_release(home)?;
        settle(home, &build);
        Some(Arc::new(ServiceUpgrader {
            home: home.to_owned(),
            build,
            release,
            lock: Arc::new(tokio::sync::Mutex::new(())),
            staging_cancels: Arc::new(Mutex::new(HashMap::new())),
        }))
    }

    /// Marks an unfinished pre-switch record (`staging` or `staged`) abandoned locally: signals
    /// any active download task to abort (keeping `.partial`) or removes an unpacked candidate dir.
    fn abandon_record(&self, r: &mut Record) -> bool {
        match r.state.phase.as_str() {
            "staging" => {
                if let Some(cancel_tx) = self
                    .staging_cancels
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(r.state.operation.as_str())
                {
                    let _ = cancel_tx.send(true);
                }
                set_phase(&self.home, r, "abandoned", None, None);
                metrics::counter!(
                    "steve_node_upgrade_abandoned_total",
                    "from_phase" => "staging",
                )
                .increment(1);
                true
            }
            "staged" => {
                let staged = r.release.clone().unwrap_or_default();
                if staged.starts_with(self.home.join("releases")) && staged != self.release {
                    let _ = std::fs::remove_dir_all(&staged);
                }
                set_phase(&self.home, r, "abandoned", None, None);
                metrics::counter!(
                    "steve_node_upgrade_abandoned_total",
                    "from_phase" => "staged",
                )
                .increment(1);
                true
            }
            _ => false,
        }
    }
}

/// The release the Node's service record (`steve node install`) names, when this very process runs
/// from it: `None` for a Node run by hand, or from another release than the installed one.
pub(crate) fn service_release(home: &Path) -> Option<PathBuf> {
    let supervised = boot_supervised();
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.join("services/node.json")).ok()?).ok()?;
    let exe = std::env::current_exe().ok()?;
    service_release_for(&record, &exe, cfg!(target_os = "macos"), supervised)
}

fn boot_supervised() -> bool {
    cfg!(target_os = "macos")
        && std::env::var_os(NODE_BOOT_SERVICE_ENV).as_deref() == Some("1".as_ref())
}

fn service_release_for(
    record: &serde_json::Value,
    executable: &Path,
    macos: bool,
    supervised: bool,
) -> Option<PathBuf> {
    if record["uninstalled"] == true {
        return None;
    }
    let key = if macos {
        if !supervised || !record["code_requirement"].is_string() {
            return None;
        }
        "boot_release"
    } else {
        "release"
    };
    let release = PathBuf::from(record[key].as_str()?);
    let exe = executable.canonicalize().ok()?;
    let release = release.canonicalize().ok()?;
    if exe != release.join("bin/steve-node").canonicalize().ok()? {
        return None;
    }
    Some(release)
}

/// Records a restart left unfinished: staging dies with the process; a switch whose helper is long
/// gone ends as what this process runs says.
fn settle(home: &Path, me: &BuildIdentity) {
    let t = now();
    for mut r in records(home) {
        match r.state.phase.as_str() {
            "staging" => {
                let msg = "the node restarted while staging".to_string();
                let mut f = NodeUpgradeFailure::new(
                    NodeUpgradeStep::Staging,
                    NodeUpgradeFailureCode::NodeFailed,
                    false,
                );
                f.detail = Some(msg.clone());
                set_phase(home, &mut r, "failed", Some(msg), Some(f));
            }
            "switching" | "linked"
                if t - r.state.updated.0 > STRANDED + r.request.health_secs as i64 * 1000 =>
            {
                if r.request.build == *me {
                    set_phase(home, &mut r, "succeeded", None, None)
                } else {
                    let msg = "the switch helper stopped before it finished".to_string();
                    let mut f = NodeUpgradeFailure::new(
                        NodeUpgradeStep::Switching,
                        NodeUpgradeFailureCode::SwitchUnknown,
                        false,
                    );
                    f.detail = Some(msg.clone());
                    set_phase(home, &mut r, "failed", Some(msg), Some(f));
                }
            }
            _ => {}
        }
    }
}

#[async_trait]
impl Upgrader for ServiceUpgrader {
    fn maintenance_pending(&self) -> bool {
        records(&self.home).iter().any(|r| !r.state.is_terminal())
    }
    fn build(&self) -> BuildIdentity {
        self.build.clone()
    }

    async fn stage(&self, _node: &LocalNode, u: NodeUpgrade) -> ApiResult<NodeUpgradeState> {
        let op = op_name(&u.operation)?.to_string();
        let _g = self.lock.lock().await;
        if let Some(r) = load(&self.home, &op).map_err(|e| err(Code::Internal, e.to_string()))? {
            if r.request != u {
                return Err(err(Code::Conflict, "another upgrade under this operation"));
            }
            return Ok(r.state);
        }
        let open_records = records(&self.home);
        if open_records.iter().any(|r| {
            !r.state.is_terminal() && !matches!(r.state.phase.as_str(), "staging" | "staged")
        }) {
            return Err(err(Code::Busy, "another upgrade is unfinished"));
        }
        // Hub enforces at most one open upgrade per Node, so receiving a new operation means any
        // leftover pre-switch record (`staging`/`staged`) whose abandon RPC never arrived is obsolete.
        for mut old in open_records
            .into_iter()
            .filter(|r| matches!(r.state.phase.as_str(), "staging" | "staged"))
        {
            let prev_op = old.state.operation.as_str().to_string();
            let prev_phase = old.state.phase.clone();
            tracing::info!(
                "superseding unfinished pre-switch node upgrade {prev_op} ({prev_phase}) with {op}"
            );
            self.abandon_record(&mut old);
        }
        check_request(&self.build, &u)?;
        let cfg_home = Home(self.home.clone());
        let pairing = cfg_home
            .pairing()
            .map_err(|e| err(Code::Unavailable, format!("pairing unavailable: {e}")))?;
        let identity = Arc::new(
            Identity::load(&cfg_home.identity())
                .map_err(|e| err(Code::Internal, format!("identity key: {e}")))?,
        );
        let download_cfg = UpgradeDownloadConfig {
            hub_url: pairing.hub_url,
            hub_id: pairing.hub_id,
            node_id: pairing.node_id,
            pin: pairing.pin,
            plain_ok: pairing.loopback && loopback_plaintext_allowed(),
            identity,
            timing: DownloadTiming::default(),
            tailcat_program: None,
        };
        let r = Record {
            state: NodeUpgradeState {
                operation: u.operation.clone(),
                phase: "staging".into(),
                version: u.build.version.clone(),
                previous: Some(self.build.version.clone()),
                error: None,
                failure: None,
                updated: Timestamp(now()),
            },
            request: u,
            release: None,
            previous_release: None,
        };
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        self.staging_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(op.clone(), cancel_tx);
        save(&self.home, &r).map_err(|e| {
            self.staging_cancels
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&op);
            err(Code::Internal, e.to_string())
        })?;
        let state = r.state.clone();
        let home = self.home.clone();
        let lock = Arc::clone(&self.lock);
        let staging_cancels = Arc::clone(&self.staging_cancels);
        let current_release = self.release.clone();
        let req = r.request.clone();
        tokio::spawn(async move {
            let outcome = stage_release_with_cancel(&home, &download_cfg, &req, cancel_rx).await;
            let _g = lock.lock().await;
            staging_cancels
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&op);
            let mut latest = match load(&home, &op) {
                Ok(Some(rec)) => rec,
                Ok(None) => return,
                Err(e) => {
                    tracing::error!("node upgrade {op}: reloading record after stage: {e}");
                    return;
                }
            };
            if latest.state.phase == "abandoned" {
                if let Ok(StageOutcome::Staged(release)) = outcome
                    && release.starts_with(home.join("releases"))
                    && release != current_release
                {
                    let _ = std::fs::remove_dir_all(&release);
                }
                return;
            }
            match outcome {
                Ok(StageOutcome::Staged(release)) => {
                    latest.release = Some(release);
                    set_phase(&home, &mut latest, "staged", None, None);
                }
                Ok(StageOutcome::Abandoned) => {
                    set_phase(&home, &mut latest, "abandoned", None, None);
                }
                Err(e) => {
                    tracing::warn!("node upgrade {op}: {}", e.message);
                    set_phase(
                        &home,
                        &mut latest,
                        "failed",
                        Some(e.message),
                        Some(*e.failure),
                    );
                }
            }
        });
        Ok(state)
    }

    async fn switch(&self, node: &LocalNode, s: UpgradeSwitch) -> ApiResult<NodeUpgradeState> {
        let op = op_name(&s.operation)?.to_string();
        let _g = self.lock.lock().await;
        let mut r = load(&self.home, &op)
            .map_err(|e| err(Code::Internal, e.to_string()))?
            .ok_or_else(|| err(Code::Invalid, "no such upgrade"))?;
        if s.abandon {
            let _ = self.abandon_record(&mut r);
            return Ok(r.state);
        }
        if r.state.phase != "staged" {
            return Ok(r.state);
        }
        let running = node.running_work()?;
        steve_node_api::upgrade_bridge::refuse_downgrade(
            &self.build.version,
            &r.request.build.version,
        )
        .map_err(Error::from)?;
        if running > 0 && !s.force {
            return Err(err(
                Code::Busy,
                format!("the node still runs {running} turns or commands"),
            ));
        }
        r.previous_release = Some(self.release.clone());
        set_phase(&self.home, &mut r, "switching", None, None);
        if let Err(e) = spawn_helper(&self.home, &op) {
            let msg = format!("starting the switch: {e}");
            let mut f = NodeUpgradeFailure::new(
                NodeUpgradeStep::Switching,
                NodeUpgradeFailureCode::NodeFailed,
                false,
            );
            f.detail = Some(msg.clone());
            set_phase(&self.home, &mut r, "failed", Some(msg), Some(f));
        }
        Ok(r.state)
    }

    fn status(&self, operation: &OperationId) -> ApiResult<NodeUpgradeState> {
        let op = op_name(operation)?;
        load(&self.home, op)
            .map_err(|e| err(Code::Internal, e.to_string()))?
            .map(|r| r.state)
            .ok_or_else(|| err(Code::Invalid, "no such upgrade"))
    }
}

/// Only the Hub's build for this very machine, and not the one it runs already.
fn check_request(me: &BuildIdentity, u: &NodeUpgrade) -> ApiResult<()> {
    if u.build.target != me.target {
        return Err(err(
            Code::Invalid,
            format!(
                "a release for {}, this node is {}",
                u.build.target, me.target
            ),
        ));
    }
    if u.build == *me {
        return Err(err(Code::Invalid, "this node already runs that release"));
    }
    if steve_node_api::upgrade_bridge::release_version(&u.build.version).is_err()
        || u.build.commit.len() != 40
        || !u.build.commit.bytes().all(|b| b.is_ascii_hexdigit())
        || u.sha256.len() != 64
        || !u.sha256.bytes().all(|b| b.is_ascii_hexdigit())
        || u.size == 0
        || u.size > ARCHIVE_MAX
    {
        return Err(err(Code::Invalid, "not a release this node takes"));
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct DownloadTiming {
    connect_timeout: Duration,
    read_timeout: Duration,
    stall_patience: Duration,
    backoff_initial: Duration,
    backoff_max: Duration,
    progress_interval: Duration,
}

impl Default for DownloadTiming {
    fn default() -> Self {
        Self {
            connect_timeout: crate::dial::DOWNLOAD_CONNECT_TIMEOUT,
            read_timeout: crate::dial::DOWNLOAD_READ_TIMEOUT,
            stall_patience: identity::UPGRADE_STAGE_STALL,
            backoff_initial: BACKOFF_INITIAL,
            backoff_max: BACKOFF_MAX,
            progress_interval: identity::UPGRADE_PROGRESS_REPORT_INTERVAL,
        }
    }
}

#[derive(Clone)]
struct UpgradeDownloadConfig {
    hub_url: String,
    hub_id: String,
    node_id: String,
    pin: Option<String>,
    plain_ok: bool,
    identity: Arc<Identity>,
    timing: DownloadTiming,
    tailcat_program: Option<PathBuf>,
}

#[derive(Debug)]
struct StageError {
    message: String,
    failure: Box<NodeUpgradeFailure>,
    delete_partial: bool,
}

impl std::fmt::Display for StageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StageError {}

fn partial_path(releases: &Path, sha256_lower: &str) -> PathBuf {
    releases.join(format!(".partial-{sha256_lower}"))
}

fn staging_stage_error(
    code: NodeUpgradeFailureCode,
    offset: Option<u64>,
    total: Option<u64>,
    delete_partial: bool,
    msg: impl Into<String>,
) -> StageError {
    let message = msg.into();
    let mut failure = NodeUpgradeFailure::new(NodeUpgradeStep::Staging, code, false);
    failure.path = Some(NodeUpgradeTransferPath::Http);
    failure.done = offset;
    failure.offset = offset;
    failure.total = total;
    failure.detail = Some(message.clone());
    StageError {
        message,
        failure: Box::new(failure),
        delete_partial,
    }
}

fn download_failed_error(
    offset: Option<u64>,
    total: Option<u64>,
    msg: impl Into<String>,
) -> StageError {
    staging_stage_error(
        NodeUpgradeFailureCode::DownloadFailed,
        offset,
        total,
        false,
        msg,
    )
}

fn local_storage_error(
    offset: Option<u64>,
    total: Option<u64>,
    msg: impl Into<String>,
) -> StageError {
    staging_stage_error(
        NodeUpgradeFailureCode::LocalStorage,
        offset,
        total,
        false,
        msg,
    )
}

fn stage_conflict_error(offset: u64, total: u64) -> StageError {
    staging_stage_error(
        NodeUpgradeFailureCode::StageConflict,
        Some(offset),
        Some(total),
        false,
        "fetching stopped: upgrade is no longer staging (HTTP 409 Conflict)",
    )
}

fn auth_refused_error(offset: u64, total: u64) -> StageError {
    staging_stage_error(
        NodeUpgradeFailureCode::AuthRefused,
        Some(offset),
        Some(total),
        false,
        "fetching refused (HTTP 403 Forbidden)",
    )
}

fn redirect_refused_error(offset: u64, total: u64, status: reqwest::StatusCode) -> StageError {
    staging_stage_error(
        NodeUpgradeFailureCode::RedirectRefused,
        Some(offset),
        Some(total),
        false,
        format!("the paired hub returned an unexpected redirect ({status}); refusing to follow"),
    )
}

fn clock_skew_error(offset: u64, total: u64, hub_ms: i64, local_ms: i64) -> StageError {
    let skew_ms = hub_ms.saturating_sub(local_ms);
    let delta_s = skew_ms / 1000;
    let message = format!(
        "fetching refused (HTTP 403 clock skew: hub clock {hub_ms} ms vs node clock {local_ms} ms, delta {delta_s} s)"
    );
    let mut failure = NodeUpgradeFailure::new(
        NodeUpgradeStep::Staging,
        NodeUpgradeFailureCode::ClockSkew,
        false,
    );
    failure.path = Some(NodeUpgradeTransferPath::Http);
    failure.done = Some(offset);
    failure.offset = Some(offset);
    failure.total = Some(total);
    failure.skew_ms = Some(skew_ms);
    failure.detail = Some(message.clone());
    StageError {
        message,
        failure: Box::new(failure),
        delete_partial: false,
    }
}

fn size_mismatch_error(done: u64, total: u64, msg: impl Into<String>) -> StageError {
    let message = msg.into();
    let mut failure = NodeUpgradeFailure::new(
        NodeUpgradeStep::Staging,
        NodeUpgradeFailureCode::SizeMismatch,
        false,
    );
    failure.path = Some(NodeUpgradeTransferPath::Http);
    failure.done = Some(done);
    failure.total = Some(total);
    failure.detail = Some(message.clone());
    StageError {
        message,
        failure: Box::new(failure),
        delete_partial: true,
    }
}

fn checksum_mismatch_error(
    done: u64,
    total: u64,
    expected_sha256: String,
    actual_sha256: String,
) -> StageError {
    let message = format!(
        "the archive's SHA256 differs from the offer (expected {expected_sha256}, got {actual_sha256})"
    );
    let mut failure = NodeUpgradeFailure::new(
        NodeUpgradeStep::Staging,
        NodeUpgradeFailureCode::ChecksumMismatch,
        false,
    );
    failure.path = Some(NodeUpgradeTransferPath::Http);
    failure.done = Some(done);
    failure.offset = Some(done);
    failure.total = Some(total);
    failure.expected_sha256 = Some(expected_sha256);
    failure.actual_sha256 = Some(actual_sha256);
    failure.detail = Some(message.clone());
    StageError {
        message,
        failure: Box::new(failure),
        delete_partial: true,
    }
}

fn transient_error_label(kind: NodeUpgradeTransientError) -> &'static str {
    match kind {
        NodeUpgradeTransientError::TunnelFailed => "tunnel failed",
        NodeUpgradeTransientError::TlsError => "TLS error",
        NodeUpgradeTransientError::ConnectFailed => "connection failed",
        NodeUpgradeTransientError::ReadTimeout => "read timeout",
        NodeUpgradeTransientError::RateLimited => "rate limited",
        NodeUpgradeTransientError::ServerError => "hub server error",
        NodeUpgradeTransientError::StreamInterrupted => "stream interrupted",
        NodeUpgradeTransientError::Unknown => "transient error",
    }
}

fn download_stall_error(
    offset: u64,
    total: u64,
    elapsed: Duration,
    transient_error: Option<NodeUpgradeTransientError>,
) -> StageError {
    let secs = elapsed.as_secs();
    let message = match transient_error {
        Some(kind) => format!(
            "fetching stalled at byte {offset} of {total} with no new data for {secs} s (last error: {})",
            transient_error_label(kind)
        ),
        None => {
            format!("fetching stalled at byte {offset} of {total} with no new data for {secs} s")
        }
    };
    let mut failure = NodeUpgradeFailure::new(
        NodeUpgradeStep::Staging,
        NodeUpgradeFailureCode::DownloadStall,
        false,
    );
    failure.path = Some(NodeUpgradeTransferPath::Http);
    failure.done = Some(offset);
    failure.offset = Some(offset);
    failure.total = Some(total);
    failure.duration_ms = Some(duration_ms_u64(elapsed));
    failure.transient_error = transient_error;
    failure.detail = Some(message.clone());
    StageError {
        message,
        failure: Box::new(failure),
        delete_partial: false,
    }
}

fn classify_reqwest_error(e: &reqwest::Error) -> NodeUpgradeTransientError {
    if steve_node_wire::tls::is_tls_failure(e) {
        return NodeUpgradeTransientError::TlsError;
    }
    if e.is_connect() {
        return NodeUpgradeTransientError::ConnectFailed;
    }
    if e.is_timeout() {
        return NodeUpgradeTransientError::ReadTimeout;
    }
    NodeUpgradeTransientError::StreamInterrupted
}

fn etag_matches(raw: &str, sha_lower: &str) -> bool {
    raw.trim()
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .is_some_and(|hex| hex.eq_ignore_ascii_case(sha_lower))
}

fn parse_content_range(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim();
    if trimmed.len() < 6 || !trimmed[..6].eq_ignore_ascii_case("bytes ") {
        return None;
    }
    let (range_part, total_part) = trimmed[6..].trim_start().split_once('/')?;
    let (start_s, end_s) = range_part.split_once('-')?;
    let start = start_s.parse::<u64>().ok()?;
    let end = end_s.parse::<u64>().ok()?;
    let total = total_part.parse::<u64>().ok()?;
    Some((start, end, total))
}

fn parse_unsatisfiable_total(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.len() < 8 || !trimmed[..8].eq_ignore_ascii_case("bytes */") {
        return None;
    }
    trimmed[8..].parse::<u64>().ok()
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

fn signed_fetch_headers(cfg: &UpgradeDownloadConfig, op: &str) -> (i64, String) {
    let at_ms = now();
    let msg = identity::upgrade_fetch_message(&cfg.hub_id, &cfg.node_id, op, at_ms);
    (at_ms, hex::encode(cfg.identity.sign(&msg)))
}

async fn open_upgrade_http(
    cfg: &UpgradeDownloadConfig,
) -> std::result::Result<crate::dial::HubUpgradeHttp, crate::dial::UpgradeHttpOpenError> {
    crate::dial::hub_upgrade_http(
        &cfg.hub_url,
        cfg.pin.as_deref(),
        cfg.plain_ok,
        cfg.timing.connect_timeout,
        cfg.timing.read_timeout,
        cfg.tailcat_program.as_deref(),
    )
    .await
}

/// Removes leftover `.partial-*` archives from other builds so switched versions leave no
/// multi-hundred-megabyte orphan files behind.
fn prune_stale_partials(releases: &Path, expected_sha_lower: &str) {
    let keep = format!(".partial-{expected_sha_lower}");
    let Ok(entries) = std::fs::read_dir(releases) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(s) = name.to_str() else {
            continue;
        };
        if s.starts_with(".partial-")
            && s != keep
            && let Err(e) = std::fs::remove_file(entry.path())
        {
            tracing::debug!(
                path = %entry.path().display(),
                error = %e,
                "could not remove stale partial upgrade archive"
            );
        }
    }
}

/// Opens an existing `.partial-<sha256>` (or creates a `0600` regular file) and streams existing
/// bytes through SHA256 so download can safely resume at `offset`.
async fn open_and_hash_partial(
    partial: PathBuf,
    expected_size: u64,
) -> Result<(std::fs::File, Sha256, u64), StageError> {
    tokio::task::spawn_blocking(move || {
        match std::fs::symlink_metadata(&partial) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    if let Err(e) = std::fs::remove_file(&partial) {
                        return Err(local_storage_error(
                            None,
                            Some(expected_size),
                            format!(
                                "removing symlink at partial archive {}: {e}",
                                partial.display()
                            ),
                        ));
                    }
                } else if !meta.is_file() {
                    return Err(local_storage_error(
                        None,
                        Some(expected_size),
                        format!("{} is not a regular file", partial.display()),
                    ));
                } else if meta.len() > expected_size {
                    return Err(size_mismatch_error(
                        meta.len(),
                        expected_size,
                        format!(
                            "the partial upgrade archive size ({}) is larger than offered ({expected_size})",
                            meta.len()
                        ),
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(local_storage_error(
                    None,
                    Some(expected_size),
                    format!("inspecting partial archive: {e}"),
                ));
            }
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&partial)
            .map_err(|e| {
                local_storage_error(
                    None,
                    Some(expected_size),
                    format!("opening partial archive: {e}"),
                )
            })?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| {
                local_storage_error(
                    None,
                    Some(expected_size),
                    format!("restricting partial archive permissions: {e}"),
                )
            })?;
        let len = file
            .metadata()
            .map_err(|e| {
                local_storage_error(
                    None,
                    Some(expected_size),
                    format!("reading partial archive metadata: {e}"),
                )
            })?
            .len();
        if len > expected_size {
            return Err(size_mismatch_error(
                len,
                expected_size,
                format!(
                    "the partial upgrade archive size ({len}) is larger than offered ({expected_size})"
                ),
            ));
        }
        let mut hash = Sha256::new();
        let mut offset = 0u64;
        let mut buf = vec![0u8; PARTIAL_HASH_BUF_BYTES];
        while offset < len {
            let n = file.read(&mut buf).map_err(|e| {
                local_storage_error(
                    Some(offset),
                    Some(expected_size),
                    format!("hashing partial archive: {e}"),
                )
            })?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
            offset += n as u64;
        }
        file.seek(SeekFrom::Start(offset)).map_err(|e| {
            local_storage_error(
                Some(offset),
                Some(expected_size),
                format!("seeking partial archive: {e}"),
            )
        })?;
        Ok((file, hash, offset))
    })
    .await
    .map_err(|e| {
        local_storage_error(
            None,
            Some(expected_size),
            format!("partial archive task failed: {e}"),
        )
    })?
}

async fn write_chunk_blocking(
    mut file: std::fs::File,
    bytes: impl AsRef<[u8]> + Send + 'static,
) -> std::io::Result<std::fs::File> {
    tokio::task::spawn_blocking(move || {
        file.write_all(bytes.as_ref())?;
        Ok(file)
    })
    .await
    .map_err(std::io::Error::other)?
}

async fn reset_partial_blocking(mut file: std::fs::File) -> std::io::Result<std::fs::File> {
    tokio::task::spawn_blocking(move || {
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        Ok(file)
    })
    .await
    .map_err(std::io::Error::other)?
}

async fn sync_partial_blocking(file: std::fs::File) -> std::io::Result<std::fs::File> {
    tokio::task::spawn_blocking(move || {
        file.sync_all()?;
        Ok(file)
    })
    .await
    .map_err(std::io::Error::other)?
}

enum ProgressReportOutcome {
    Sent,
    Conflict,
    Transient,
}

async fn post_progress_parts(
    client: &reqwest::Client,
    base: &str,
    hub_id: &str,
    node_id: &str,
    identity: &Identity,
    op: &str,
    received: u64,
) -> ProgressReportOutcome {
    let at_ms = now();
    let msg = identity::upgrade_progress_message(hub_id, node_id, op, at_ms, received);
    let sig_hex = hex::encode(identity.sign(&msg));
    let url = format!("{base}/node/upgrades/{op}/progress");
    match client
        .post(url)
        .header(identity::UPGRADE_FETCH_NODE_HEADER, node_id)
        .header(identity::UPGRADE_FETCH_AT_HEADER, at_ms.to_string())
        .header(identity::UPGRADE_FETCH_SIG_HEADER, sig_hex)
        .json(&serde_json::json!({ "received": received }))
        .send()
        .await
    {
        Ok(r) if r.status() == reqwest::StatusCode::CONFLICT => ProgressReportOutcome::Conflict,
        Ok(r) if r.status().is_success() => ProgressReportOutcome::Sent,
        Ok(r) => {
            tracing::debug!("node upgrade {op}: progress report returned {}", r.status());
            ProgressReportOutcome::Transient
        }
        Err(e) => {
            tracing::debug!("node upgrade {op}: progress report failed: {e}");
            ProgressReportOutcome::Transient
        }
    }
}

struct ProgressReporter {
    tx: tokio::sync::watch::Sender<Option<u64>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for ProgressReporter {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ProgressReporter {
    fn spawn(
        http: &crate::dial::HubUpgradeHttp,
        cfg: &UpgradeDownloadConfig,
        op: &str,
        conflict: Arc<AtomicBool>,
        last_reported: Arc<Mutex<Option<u64>>>,
    ) -> Self {
        let (tx, mut rx) = tokio::sync::watch::channel(None::<u64>);
        let client = http.progress.clone();
        let base = http.base.clone();
        let hub_id = cfg.hub_id.clone();
        let node_id = cfg.node_id.clone();
        let identity = Arc::clone(&cfg.identity);
        let op = op.to_string();
        let interval = cfg.timing.progress_interval;
        let task = tokio::spawn(async move {
            let mut next_allowed = tokio::time::Instant::now() + interval;
            loop {
                if rx.changed().await.is_err() {
                    break;
                }
                if !interval.is_zero() {
                    let sleep = tokio::time::sleep_until(next_allowed);
                    tokio::pin!(sleep);
                    while tokio::time::Instant::now() < next_allowed {
                        tokio::select! {
                            () = &mut sleep => break,
                            res = rx.changed() => {
                                if res.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                }
                let latest = *rx.borrow_and_update();
                let Some(received) = latest else {
                    continue;
                };
                if *last_reported.lock().unwrap_or_else(|e| e.into_inner()) == Some(received) {
                    continue;
                }
                match post_progress_parts(
                    &client, &base, &hub_id, &node_id, &identity, &op, received,
                )
                .await
                {
                    ProgressReportOutcome::Sent => {
                        *last_reported.lock().unwrap_or_else(|e| e.into_inner()) = Some(received);
                    }
                    ProgressReportOutcome::Conflict => {
                        conflict.store(true, Ordering::Release);
                        break;
                    }
                    ProgressReportOutcome::Transient => {}
                }
                next_allowed = tokio::time::Instant::now() + interval;
            }
        });
        Self { tx, task }
    }

    fn report(&self, offset: u64) {
        let _ = self.tx.send(Some(offset));
    }
}

fn drop_download_http(
    http: &mut Option<crate::dial::HubUpgradeHttp>,
    reporter: &mut Option<ProgressReporter>,
) {
    if http.as_ref().is_some_and(|h| h.tunnel.is_some()) {
        *reporter = None;
    }
    *http = None;
}

struct StallTracker {
    highest_offset: u64,
    last_new_byte: tokio::time::Instant,
    backoff: Duration,
    backoff_initial: Duration,
    backoff_max: Duration,
    stall_patience: Duration,
    last_transient: Option<NodeUpgradeTransientError>,
}

impl StallTracker {
    fn new(initial_offset: u64, timing: &DownloadTiming) -> Self {
        Self {
            highest_offset: initial_offset,
            last_new_byte: tokio::time::Instant::now(),
            backoff: timing.backoff_initial,
            backoff_initial: timing.backoff_initial,
            backoff_max: timing.backoff_max,
            stall_patience: timing.stall_patience,
            last_transient: None,
        }
    }

    fn observe_offset(&mut self, next_offset: u64) {
        if next_offset > self.highest_offset {
            self.highest_offset = next_offset;
            self.last_new_byte = tokio::time::Instant::now();
            self.backoff = self.backoff_initial;
            self.last_transient = None;
        }
    }

    fn remaining(&self) -> Duration {
        self.stall_patience
            .saturating_sub(self.last_new_byte.elapsed())
    }

    fn clear_transient(&mut self) {
        self.last_transient = None;
    }

    fn record_transient(
        &mut self,
        kind: NodeUpgradeTransientError,
        retry_after: Option<Duration>,
    ) -> Duration {
        self.last_transient = Some(kind);
        let remaining = self.remaining();
        let ra = retry_after.map(|d| d.min(self.backoff_max));
        let wait = ra
            .map_or(self.backoff, |d| self.backoff.max(d))
            .min(remaining);
        self.backoff = (self.backoff * 2).min(self.backoff_max);
        wait
    }

    fn stall_error(
        &self,
        offset: u64,
        total: u64,
        default_cause: Option<NodeUpgradeTransientError>,
    ) -> StageError {
        download_stall_error(
            offset,
            total,
            self.last_new_byte.elapsed(),
            self.last_transient.or(default_cause),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FetchOutcome {
    Ok,
    CachedPartial,
}

impl FetchOutcome {
    fn metric_label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::CachedPartial => "cached_partial",
        }
    }
}

enum FetchStep {
    Ok(FetchOutcome),
    Cancelled,
}

#[derive(Debug)]
enum StageOutcome {
    Staged(PathBuf),
    Abandoned,
}

/// Fetch, check, unpack and verify, cancelling promptly when `cancel_rx` turns `true` while
/// leaving `.partial-<sha256>` on disk so a later operation for the same build resumes.
async fn stage_release_with_cancel(
    home: &Path,
    cfg: &UpgradeDownloadConfig,
    u: &NodeUpgrade,
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<StageOutcome, StageError> {
    let started = Instant::now();
    let res = stage_release_inner(home, cfg, u, &mut cancel_rx).await;
    let outcome = match &res {
        Ok((StageOutcome::Staged(_), Some(fetch_outcome))) => fetch_outcome.metric_label(),
        Ok((StageOutcome::Staged(_), None)) => FetchOutcome::Ok.metric_label(),
        Ok((StageOutcome::Abandoned, _)) => "abandoned",
        Err(e) => e.failure.code.metric_label(),
    };
    metrics::histogram!(
        "steve_node_upgrade_http_duration_seconds",
        "outcome" => outcome,
    )
    .record(started.elapsed().as_secs_f64());
    res.map(|(stage_outcome, _)| stage_outcome)
}

async fn await_or_cancel<F: std::future::Future>(
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    fut: F,
) -> Option<F::Output> {
    if *cancel_rx.borrow() {
        return None;
    }
    tokio::pin!(fut);
    loop {
        tokio::select! {
            biased;
            changed = cancel_rx.changed() => {
                if changed.is_err() || *cancel_rx.borrow() {
                    return None;
                }
            }
            out = &mut fut => return Some(out),
        }
    }
}

async fn stage_release_inner(
    home: &Path,
    cfg: &UpgradeDownloadConfig,
    u: &NodeUpgrade,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<(StageOutcome, Option<FetchOutcome>), StageError> {
    if *cancel_rx.borrow() {
        return Ok((StageOutcome::Abandoned, None));
    }
    let releases = home.join("releases");
    if let Err(e) = std::fs::create_dir_all(&releases) {
        return Err(local_storage_error(
            None,
            Some(u.size),
            format!("creating releases dir: {e}"),
        ));
    }
    let op = u.operation.as_str();
    let sha_lower = u.sha256.to_ascii_lowercase();
    prune_stale_partials(&releases, &sha_lower);
    let partial = partial_path(&releases, &sha_lower);
    let staging = releases.join(format!(".upgrade-{op}"));

    let fetch_outcome = match fetch_http(cfg, u, &partial, &sha_lower, cancel_rx).await {
        Ok(FetchStep::Ok(outcome)) => outcome,
        Ok(FetchStep::Cancelled) => return Ok((StageOutcome::Abandoned, None)),
        Err(e) => {
            if e.delete_partial {
                let _ = std::fs::remove_file(&partial);
            }
            return Err(e);
        }
    };

    if *cancel_rx.borrow() {
        return Ok((StageOutcome::Abandoned, None));
    }

    let (a, s, b) = (partial.clone(), staging.clone(), u.build.clone());
    let home_dir = home.to_owned();
    let unpack_res = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        unpack(&a, &s)?;
        if boot_supervised() {
            InstalledService::open(&home_dir)?
                .0
                .prepare_boot_upgrade(&s)?;
        }
        verify(&s, &b)
    })
    .await;
    // Partial archive already matched SHA256: remove it after unpack/verify regardless of outcome
    // so valid-hash archives with invalid release contents leave no partial file behind.
    let _ = std::fs::remove_file(&partial);
    if let Err(e) = unpack_res.map_err(anyhow::Error::from).and_then(|r| r) {
        if staging.exists() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        if *cancel_rx.borrow() {
            return Ok((StageOutcome::Abandoned, None));
        }
        let message = format!("{e:#}");
        let mut failure = NodeUpgradeFailure::new(
            NodeUpgradeStep::Staging,
            NodeUpgradeFailureCode::UnpackFailed,
            false,
        );
        failure.path = Some(NodeUpgradeTransferPath::Http);
        failure.done = Some(u.size);
        failure.total = Some(u.size);
        failure.detail = Some(message.clone());
        return Err(StageError {
            message,
            failure: Box::new(failure),
            delete_partial: true,
        });
    }
    if *cancel_rx.borrow() {
        if staging.exists() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        return Ok((StageOutcome::Abandoned, None));
    }

    let mut dest = releases.join(&u.build.version);
    if dest.exists() {
        let short: String = op
            .chars()
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        dest = releases.join(format!("{}-{short}", u.build.version));
    }
    if let Err(e) =
        std::fs::rename(&staging, &dest).and_then(|()| std::fs::File::open(&releases)?.sync_all())
    {
        if staging.exists() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        return Err(local_storage_error(
            Some(u.size),
            Some(u.size),
            format!("moving staged release into place: {e}"),
        ));
    }
    Ok((StageOutcome::Staged(dest), Some(fetch_outcome)))
}

async fn read_clock_skew_detail(
    mut resp: reqwest::Response,
    offset: u64,
    total: u64,
) -> StageError {
    let local_ms = now();
    let mut buf = Vec::new();
    let mut overflow_or_err = false;
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if buf.len().saturating_add(chunk.len()) > CLOCK_SKEW_BODY_MAX_BYTES {
                    overflow_or_err = true;
                    break;
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => {
                overflow_or_err = true;
                break;
            }
        }
    }
    if !overflow_or_err
        && !buf.is_empty()
        && let Ok(identity::UpgradeHttpRefusal::ClockSkew { hub_ms }) =
            serde_json::from_slice::<identity::UpgradeHttpRefusal>(&buf)
    {
        return clock_skew_error(offset, total, hub_ms, local_ms);
    }
    auth_refused_error(offset, total)
}

async fn fetch_http(
    cfg: &UpgradeDownloadConfig,
    u: &NodeUpgrade,
    partial: &Path,
    sha_lower: &str,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<FetchStep, StageError> {
    match fetch_http_once(cfg, u, partial, sha_lower, cancel_rx).await {
        Ok(step) => Ok(step),
        Err((e, true)) if e.failure.code == NodeUpgradeFailureCode::ChecksumMismatch => {
            if *cancel_rx.borrow() {
                return Ok(FetchStep::Cancelled);
            }
            tracing::warn!(
                "node upgrade {}: resumed partial failed SHA256 verification; removing and retrying from offset 0",
                u.operation
            );
            metrics::counter!("steve_node_upgrade_http_retries_total").increment(1);
            let _ = std::fs::remove_file(partial);
            fetch_http_once(cfg, u, partial, sha_lower, cancel_rx)
                .await
                .map_err(|(err, _)| err)
        }
        Err((e, _)) => Err(e),
    }
}

async fn fetch_http_once(
    cfg: &UpgradeDownloadConfig,
    u: &NodeUpgrade,
    partial: &Path,
    sha_lower: &str,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> std::result::Result<FetchStep, (StageError, bool)> {
    if *cancel_rx.borrow() {
        return Ok(FetchStep::Cancelled);
    }
    let (mut file, mut hash, mut offset) = open_and_hash_partial(partial.to_path_buf(), u.size)
        .await
        .map_err(|e| (e, false))?;
    if *cancel_rx.borrow() {
        return Ok(FetchStep::Cancelled);
    }
    let mut resumed_from_partial = offset > 0;
    if offset == u.size {
        let actual = hex::encode(hash.finalize());
        if actual == sha_lower {
            return Ok(FetchStep::Ok(FetchOutcome::CachedPartial));
        }
        return Err((
            checksum_mismatch_error(offset, u.size, sha_lower.to_string(), actual),
            resumed_from_partial,
        ));
    }

    let op = u.operation.as_str();
    let mut http: Option<crate::dial::HubUpgradeHttp> = None;
    let mut reporter: Option<ProgressReporter> = None;
    let conflict = Arc::new(AtomicBool::new(false));
    let last_reported = Arc::new(Mutex::new(None::<u64>));
    let mut stall = StallTracker::new(offset, &cfg.timing);

    while offset < u.size {
        if *cancel_rx.borrow() {
            drop_download_http(&mut http, &mut reporter);
            return Ok(FetchStep::Cancelled);
        }
        if conflict.load(Ordering::Acquire) {
            return Err((stage_conflict_error(offset, u.size), resumed_from_partial));
        }
        let remaining = stall.remaining();
        if remaining.is_zero() {
            return Err((
                stall.stall_error(offset, u.size, None),
                resumed_from_partial,
            ));
        }

        if let Some(h) = http.as_mut()
            && let Some(t) = h.tunnel.as_mut()
            && !t.alive()
        {
            reporter = None;
            http = None;
        }
        if http.is_none() {
            let Some(open_res) = await_or_cancel(
                cancel_rx,
                tokio::time::timeout(remaining, open_upgrade_http(cfg)),
            )
            .await
            else {
                drop_download_http(&mut http, &mut reporter);
                return Ok(FetchStep::Cancelled);
            };
            match open_res {
                Ok(Ok(h)) => {
                    if reporter.is_none() || h.tunnel.is_some() {
                        reporter = Some(ProgressReporter::spawn(
                            &h,
                            cfg,
                            op,
                            Arc::clone(&conflict),
                            Arc::clone(&last_reported),
                        ));
                    }
                    http = Some(h);
                }
                Ok(Err(e)) => {
                    tracing::debug!("node upgrade {op}: opening HTTP download failed: {e:#}");
                    metrics::counter!("steve_node_upgrade_http_retries_total").increment(1);
                    let wait = stall.record_transient(e.kind, None);
                    if !wait.is_zero()
                        && await_or_cancel(cancel_rx, tokio::time::sleep(wait))
                            .await
                            .is_none()
                    {
                        drop_download_http(&mut http, &mut reporter);
                        return Ok(FetchStep::Cancelled);
                    }
                    continue;
                }
                Err(_) => {
                    return Err((
                        stall.stall_error(
                            offset,
                            u.size,
                            Some(NodeUpgradeTransientError::ConnectFailed),
                        ),
                        resumed_from_partial,
                    ));
                }
            }
        }
        let client_ref = http.as_ref().expect("opened above");
        let (at_ms, sig_hex) = signed_fetch_headers(cfg, op);
        let url = format!("{}/node/upgrades/{op}", client_ref.base);
        let mut req = client_ref
            .download
            .get(&url)
            .header(identity::UPGRADE_FETCH_NODE_HEADER, &cfg.node_id)
            .header(identity::UPGRADE_FETCH_AT_HEADER, at_ms.to_string())
            .header(identity::UPGRADE_FETCH_SIG_HEADER, sig_hex);
        if offset > 0 {
            req = req
                .header(reqwest::header::RANGE, format!("bytes={offset}-"))
                .header(reqwest::header::IF_RANGE, format!("\"{sha_lower}\""));
        }

        let Some(send_res) =
            await_or_cancel(cancel_rx, tokio::time::timeout(remaining, req.send())).await
        else {
            drop_download_http(&mut http, &mut reporter);
            return Ok(FetchStep::Cancelled);
        };
        let mut resp = match send_res {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                tracing::debug!("node upgrade {op}: GET failed at {offset}: {e}");
                metrics::counter!("steve_node_upgrade_http_retries_total").increment(1);
                drop_download_http(&mut http, &mut reporter);
                let wait = stall.record_transient(classify_reqwest_error(&e), None);
                if !wait.is_zero()
                    && await_or_cancel(cancel_rx, tokio::time::sleep(wait))
                        .await
                        .is_none()
                {
                    return Ok(FetchStep::Cancelled);
                }
                continue;
            }
            Err(_) => {
                return Err((
                    stall.stall_error(offset, u.size, Some(NodeUpgradeTransientError::ReadTimeout)),
                    resumed_from_partial,
                ));
            }
        };

        let status = resp.status();
        metrics::counter!(
            "steve_node_upgrade_http_requests_total",
            "status" => status.as_u16().to_string(),
        )
        .increment(1);

        if status == reqwest::StatusCode::CONFLICT {
            return Err((stage_conflict_error(offset, u.size), resumed_from_partial));
        }
        if status == reqwest::StatusCode::FORBIDDEN {
            return Err((
                read_clock_skew_detail(resp, offset, u.size).await,
                resumed_from_partial,
            ));
        }
        if status.is_redirection() {
            return Err((
                redirect_refused_error(offset, u.size, status),
                resumed_from_partial,
            ));
        }
        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            let server_total = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_unsatisfiable_total);
            return Err((
                size_mismatch_error(
                    offset,
                    server_total.unwrap_or(u.size),
                    format!("the partial archive size ({offset}) cannot be resumed (HTTP 416)"),
                ),
                resumed_from_partial,
            ));
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS
            || status == reqwest::StatusCode::REQUEST_TIMEOUT
            || status.is_server_error()
        {
            let kind = if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                NodeUpgradeTransientError::RateLimited
            } else if status == reqwest::StatusCode::REQUEST_TIMEOUT {
                NodeUpgradeTransientError::ReadTimeout
            } else {
                NodeUpgradeTransientError::ServerError
            };
            let retry_after = (status == reqwest::StatusCode::TOO_MANY_REQUESTS)
                .then(|| parse_retry_after(resp.headers()))
                .flatten();
            tracing::debug!("node upgrade {op}: transient HTTP {status} at {offset}");
            metrics::counter!("steve_node_upgrade_http_retries_total").increment(1);
            let wait = stall.record_transient(kind, retry_after);
            if !wait.is_zero()
                && await_or_cancel(cancel_rx, tokio::time::sleep(wait))
                    .await
                    .is_none()
            {
                drop_download_http(&mut http, &mut reporter);
                return Ok(FetchStep::Cancelled);
            }
            continue;
        }
        if !matches!(
            status,
            reqwest::StatusCode::OK | reqwest::StatusCode::PARTIAL_CONTENT
        ) {
            return Err((
                download_failed_error(
                    Some(offset),
                    Some(u.size),
                    format!("fetching failed with terminal status {status}"),
                ),
                resumed_from_partial,
            ));
        }

        if let Some(etag) = resp.headers().get(reqwest::header::ETAG) {
            let valid = etag
                .to_str()
                .ok()
                .is_some_and(|raw| etag_matches(raw, sha_lower));
            if !valid {
                return Err((
                    download_failed_error(
                        Some(offset),
                        Some(u.size),
                        "the hub served an ETag differing from the offered SHA256",
                    ),
                    resumed_from_partial,
                ));
            }
        }

        if status == reqwest::StatusCode::OK {
            if let Some(cl) = resp.content_length()
                && cl != u.size
            {
                return Err((
                    size_mismatch_error(
                        cl,
                        u.size,
                        format!(
                            "the archive's size ({cl}) differs from the offer ({})",
                            u.size
                        ),
                    ),
                    resumed_from_partial,
                ));
            }
            if offset > 0 {
                file = reset_partial_blocking(file).await.map_err(|e| {
                    (
                        local_storage_error(
                            Some(offset),
                            Some(u.size),
                            format!("resetting partial archive after full 200 response: {e}"),
                        ),
                        resumed_from_partial,
                    )
                })?;
                hash = Sha256::new();
                offset = 0;
                resumed_from_partial = false;
                *last_reported.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
        } else {
            let Some(cr_raw) = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
            else {
                return Err((
                    download_failed_error(
                        Some(offset),
                        Some(u.size),
                        "HTTP 206 Partial Content response lacked Content-Range",
                    ),
                    resumed_from_partial,
                ));
            };
            let Some((start, end, total)) = parse_content_range(cr_raw) else {
                return Err((
                    download_failed_error(
                        Some(offset),
                        Some(u.size),
                        format!("malformed Content-Range header: {cr_raw}"),
                    ),
                    resumed_from_partial,
                ));
            };
            if total != u.size {
                return Err((
                    size_mismatch_error(
                        total,
                        u.size,
                        format!(
                            "the archive's size ({total}) differs from the offer ({})",
                            u.size
                        ),
                    ),
                    resumed_from_partial,
                ));
            }
            if start != offset || end < start || end >= total {
                return Err((
                    download_failed_error(
                        Some(offset),
                        Some(u.size),
                        format!("unexpected Content-Range {cr_raw} for local offset {offset}"),
                    ),
                    resumed_from_partial,
                ));
            }
            let expected_len = end - start + 1;
            if let Some(cl) = resp.content_length()
                && cl != expected_len
            {
                return Err((
                    download_failed_error(
                        Some(offset),
                        Some(u.size),
                        format!(
                            "Content-Length ({cl}) does not match Content-Range span ({expected_len})"
                        ),
                    ),
                    resumed_from_partial,
                ));
            }
        }

        stall.clear_transient();
        let mut stream_err: Option<NodeUpgradeTransientError> = None;
        loop {
            if *cancel_rx.borrow() {
                drop_download_http(&mut http, &mut reporter);
                return Ok(FetchStep::Cancelled);
            }
            if conflict.load(Ordering::Acquire) {
                return Err((stage_conflict_error(offset, u.size), resumed_from_partial));
            }
            let chunk_budget = stall.remaining();
            if chunk_budget.is_zero() {
                return Err((
                    stall.stall_error(offset, u.size, Some(NodeUpgradeTransientError::ReadTimeout)),
                    resumed_from_partial,
                ));
            }
            let Some(chunk_res) =
                await_or_cancel(cancel_rx, tokio::time::timeout(chunk_budget, resp.chunk())).await
            else {
                drop_download_http(&mut http, &mut reporter);
                return Ok(FetchStep::Cancelled);
            };
            match chunk_res {
                Ok(Ok(Some(chunk))) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    let Some(next_offset) = offset.checked_add(chunk.len() as u64) else {
                        return Err((
                            size_mismatch_error(
                                u64::MAX,
                                u.size,
                                "the archive is larger than offered",
                            ),
                            resumed_from_partial,
                        ));
                    };
                    if next_offset > u.size {
                        return Err((
                            size_mismatch_error(
                                next_offset,
                                u.size,
                                "the archive is larger than offered",
                            ),
                            resumed_from_partial,
                        ));
                    }
                    hash.update(&chunk);
                    let chunk_len = chunk.len() as u64;
                    file = write_chunk_blocking(file, chunk).await.map_err(|e| {
                        (
                            local_storage_error(
                                Some(offset),
                                Some(u.size),
                                format!("writing partial archive: {e}"),
                            ),
                            resumed_from_partial,
                        )
                    })?;
                    offset = next_offset;
                    metrics::counter!("steve_node_upgrade_http_bytes_total").increment(chunk_len);
                    stall.observe_offset(next_offset);
                    if let Some(rep) = reporter.as_ref() {
                        rep.report(offset);
                    }
                    if conflict.load(Ordering::Acquire) {
                        return Err((stage_conflict_error(offset, u.size), resumed_from_partial));
                    }
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    tracing::debug!("node upgrade {op}: stream interrupted at {offset}: {e}");
                    stream_err = Some(classify_reqwest_error(&e));
                    break;
                }
                Err(_) => {
                    return Err((
                        stall.stall_error(
                            offset,
                            u.size,
                            Some(NodeUpgradeTransientError::ReadTimeout),
                        ),
                        resumed_from_partial,
                    ));
                }
            }
        }

        if offset < u.size {
            if stall.remaining().is_zero() {
                return Err((
                    stall.stall_error(
                        offset,
                        u.size,
                        Some(stream_err.unwrap_or(NodeUpgradeTransientError::StreamInterrupted)),
                    ),
                    resumed_from_partial,
                ));
            }
            if stream_err.is_some() {
                drop_download_http(&mut http, &mut reporter);
            }
            metrics::counter!("steve_node_upgrade_http_retries_total").increment(1);
            let kind = stream_err.unwrap_or(NodeUpgradeTransientError::StreamInterrupted);
            let wait = stall.record_transient(kind, None);
            if !wait.is_zero()
                && await_or_cancel(cancel_rx, tokio::time::sleep(wait))
                    .await
                    .is_none()
            {
                drop_download_http(&mut http, &mut reporter);
                return Ok(FetchStep::Cancelled);
            }
        }
    }

    if *cancel_rx.borrow() {
        drop_download_http(&mut http, &mut reporter);
        return Ok(FetchStep::Cancelled);
    }
    drop(reporter);
    if conflict.load(Ordering::Acquire) {
        return Err((stage_conflict_error(offset, u.size), resumed_from_partial));
    }

    sync_partial_blocking(file).await.map_err(|e| {
        (
            local_storage_error(
                Some(offset),
                Some(u.size),
                format!("syncing downloaded archive: {e}"),
            ),
            resumed_from_partial,
        )
    })?;
    if offset != u.size {
        return Err((
            size_mismatch_error(offset, u.size, "the archive's size differs from the offer"),
            resumed_from_partial,
        ));
    }
    let actual = hex::encode(hash.finalize());
    if actual != sha_lower {
        return Err((
            checksum_mismatch_error(offset, u.size, sha_lower.to_string(), actual),
            resumed_from_partial,
        ));
    }
    let final_sent = *last_reported.lock().unwrap_or_else(|e| e.into_inner());
    if final_sent != Some(offset)
        && let Some(ref client_ref) = http
        && matches!(
            post_progress_parts(
                &client_ref.progress,
                &client_ref.base,
                &cfg.hub_id,
                &cfg.node_id,
                &cfg.identity,
                op,
                offset,
            )
            .await,
            ProgressReportOutcome::Conflict
        )
    {
        return Err((stage_conflict_error(offset, u.size), resumed_from_partial));
    }
    Ok(FetchStep::Ok(FetchOutcome::Ok))
}

/// Plain files and directories under `dest`, nothing outside it, no links, no devices.
fn unpack(archive: &Path, dest: &Path) -> anyhow::Result<()> {
    std::fs::create_dir(dest)?;
    std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o755))?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(std::fs::File::open(archive)?));
    let mut total = 0u64;
    for entry in tar.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        anyhow::ensure!(
            path.components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
            "an archive entry outside the release: {}",
            path.display()
        );
        let target = dest.join(&path);
        match entry.header().entry_type() {
            tar::EntryType::Directory => {
                std::fs::create_dir_all(&target)?;
            }
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                total += entry.size();
                anyhow::ensure!(total <= UNPACKED_MAX, "the archive unpacks too large");
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let exec = entry.header().mode().unwrap_or(0) & 0o111 != 0;
                let mut out = std::fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(if exec { 0o755 } else { 0o644 })
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&target)?;
                let mut buf = Vec::new();
                entry.read_to_end(&mut buf)?;
                out.write_all(&buf)?;
                out.sync_all()?;
            }
            // the archive's own metadata
            tar::EntryType::XGlobalHeader | tar::EntryType::XHeader => {}
            other => anyhow::bail!(
                "an archive entry that is not a plain file: {} ({other:?})",
                path.display()
            ),
        }
    }
    Ok(())
}

/// The release, Node and CLI report the offered build. Every package carries both binaries.
fn verify(dir: &Path, want: &BuildIdentity) -> anyhow::Result<()> {
    use anyhow::Context;
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("release.json")).context("release.json")?)
            .context("release.json")?;
    anyhow::ensure!(
        manifest["format_version"] == 1
            && manifest["version"] == want.version.as_str()
            && manifest["commit"] == want.commit.as_str(),
        "release.json is not the offered release"
    );
    for name in ["bin/steve-node", "bin/steve"] {
        let bin = dir.join(name);
        let meta = std::fs::symlink_metadata(&bin).with_context(|| {
            format!("missing {name}; use a complete verified installer or Node upgrade package")
        })?;
        anyhow::ensure!(
            meta.is_file() && meta.permissions().mode() & 0o111 != 0,
            "{name} is not an executable file"
        );
        let program = steve_runtime::process::resolve_program(bin.as_os_str(), None, None)
            .with_context(|| format!("resolving {name}"))?;
        let out = std::process::Command::new(&program)
            .arg("--build-info")
            .env_clear()
            .stdin(std::process::Stdio::null())
            .output()
            .with_context(|| format!("running {name} --build-info"))?;
        anyhow::ensure!(out.status.success(), "{name} --build-info failed");
        let info: serde_json::Value =
            serde_json::from_slice(&out.stdout).with_context(|| format!("{name} --build-info"))?;
        anyhow::ensure!(
            info["version"] == want.version.as_str()
                && info["commit"] == want.commit.as_str()
                && info["target"] == want.target.as_str(),
            "{name} is not the offered build"
        );
    }
    Ok(())
}

/// `steve-node upgrade-switch <op>`, detached from the service so stopping it does not stop the
/// helper.
fn spawn_helper(home: &Path, op: &str) -> std::io::Result<()> {
    spawn_detached(home, &["upgrade-switch", op], &format!("upgrade-{op}"))
}

/// This binary with `args`, detached from the service so stopping the service does not stop it:
/// its own session, and its own systemd scope (`steve-node-<name>`) under systemd. Its output goes
/// to `<home>/logs/node-<name>.log`.
pub(crate) fn spawn_detached(home: &Path, args: &[&str], name: &str) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let logs = home.join("logs");
    std::fs::create_dir_all(&logs)?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(logs.join(format!("node-{name}.log")))?;
    let systemd =
        std::env::var_os("INVOCATION_ID").is_some() && Path::new("/usr/bin/systemd-run").exists();
    let mut cmd = if systemd {
        let mut c = steve_runtime::process::DetachedCommand::new("/usr/bin/systemd-run");
        c.args(["--user", "--scope", "--collect", "--quiet"])
            .arg(format!("--unit=steve-node-{name}"))
            .arg(&exe);
        c
    } else {
        steve_runtime::process::DetachedCommand::new(&exe)
    };
    cmd.args(args).env("STEVE_HOME", home);
    steve_runtime::process::spawn_detached(
        &cmd,
        steve_runtime::process::DetachedStdio::Null,
        steve_runtime::process::DetachedStdio::File(&log),
        steve_runtime::process::DetachedStdio::File(&log),
    )
    .map(|_| ())
}

/// What the switch does to the service, as `steve node stop|update|start` do it.
pub trait ServiceOps {
    fn supervised(&self) -> bool {
        false
    }
    fn stop(&mut self) -> anyhow::Result<()>;
    fn update(&mut self, release: &Path) -> anyhow::Result<()>;
    fn start(&mut self) -> anyhow::Result<()>;
}

/// The Node's own user service (launchd or systemd).
pub struct InstalledService(pub(crate) steve_install::service::Service);

impl InstalledService {
    pub fn open(home: &Path) -> anyhow::Result<InstalledService> {
        Ok(InstalledService(steve_install::service::Service::new(
            "node", home, None,
        )?))
    }
}

impl ServiceOps for InstalledService {
    fn supervised(&self) -> bool {
        boot_supervised()
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        self.0.dispatch("stop", None, 0).map(|_| ())
    }
    fn update(&mut self, release: &Path) -> anyhow::Result<()> {
        // the service manager may need a moment to let the stopped process go
        self.0.dispatch("update", Some(release), 60).map(|_| ())
    }
    fn start(&mut self) -> anyhow::Result<()> {
        self.0.dispatch("start", None, 0).map(|_| ())
    }
}

/// The helper's whole job, for the record `op` in `switching`: switch, wait for the new Node to
/// link, else go back. `poll`: how often it looks at the record meanwhile.
pub fn run_switch(
    home: &Path,
    op: &str,
    svc: &mut dyn ServiceOps,
    poll: Duration,
) -> anyhow::Result<NodeUpgradeState> {
    use anyhow::Context;
    let mut r = load(home, op)?.context("no such upgrade")?;
    anyhow::ensure!(
        r.state.phase == "switching",
        "the upgrade is {}, not switching",
        r.state.phase
    );
    let new = r.release.clone().context("nothing staged")?;
    let old = r
        .previous_release
        .clone()
        .context("no release to go back to")?;
    // let the node's answer to the switch reach the Hub before the node stops
    std::thread::sleep(poll.min(Duration::from_secs(1)));
    let Some(started) = start_staged_release(home, op, &mut r, svc, &new) else {
        return Ok(r.state);
    };
    let deadline = Instant::now() + Duration::from_secs(r.request.health_secs.max(1) as u64);
    let mut linked = false;
    if started.is_ok() {
        while Instant::now() < deadline {
            if load(home, op)?.is_some_and(|x| x.state.phase == "linked") {
                linked = true;
                break;
            }
            std::thread::sleep(poll);
        }
    }
    if linked {
        r = load(home, op)?.context("the record went away")?;
        set_phase(home, &mut r, "succeeded", None, None);
        tracing::info!("node upgrade {op}: the new release linked");
        return Ok(r.state);
    }
    let (why, rb_failure) = match started {
        Err(e) => {
            let msg = format!("the new release did not start: {e:#}");
            let mut f = NodeUpgradeFailure::new(
                NodeUpgradeStep::Switching,
                NodeUpgradeFailureCode::RolledBack,
                true,
            );
            f.detail = Some(msg.clone());
            (msg, f)
        }
        Ok(()) => {
            let secs = r.request.health_secs.max(1);
            let msg = format!(
                "the new release did not link to the hub within {} s",
                r.request.health_secs
            );
            let mut f = NodeUpgradeFailure::new(
                NodeUpgradeStep::Switching,
                NodeUpgradeFailureCode::RollbackFailedHealth,
                true,
            );
            f.duration_ms = Some(secs as u64 * 1000);
            f.detail = Some(msg.clone());
            (msg, f)
        }
    };
    rollback_release(home, op, &mut r, svc, &old, why, rb_failure);
    Ok(r.state)
}

/// Stop and update before starting the staged build; failed preparation resumes the old one.
fn start_staged_release(
    home: &Path,
    op: &str,
    r: &mut Record,
    svc: &mut dyn ServiceOps,
    new: &Path,
) -> Option<anyhow::Result<()>> {
    let supervised = svc.supervised();
    if !supervised && let Err(e) = svc.stop() {
        // still the old release, maybe still running: make sure it runs
        let _ = svc.start();
        let msg = format!("stopping the node: {e:#}");
        let mut f = NodeUpgradeFailure::new(
            NodeUpgradeStep::Switching,
            NodeUpgradeFailureCode::NodeFailed,
            false,
        );
        f.detail = Some(msg.clone());
        set_phase(home, r, "failed", Some(msg), Some(f));
        return None;
    }
    tracing::info!("node upgrade {op}: switching to {}", new.display());
    if let Err(e) = svc.update(new) {
        if !supervised {
            let _ = svc.start();
        }
        let msg = format!("switching the release: {e:#}");
        let mut f = NodeUpgradeFailure::new(
            NodeUpgradeStep::Switching,
            NodeUpgradeFailureCode::NodeFailed,
            false,
        );
        f.detail = Some(msg.clone());
        set_phase(home, r, "failed", Some(msg), Some(f));
        return None;
    }
    Some(if supervised { Ok(()) } else { svc.start() })
}

/// Restore the old release after failed health admission, preserving short-circuit order.
fn rollback_release(
    home: &Path,
    op: &str,
    r: &mut Record,
    svc: &mut dyn ServiceOps,
    old: &Path,
    why: String,
    rb_failure: NodeUpgradeFailure,
) {
    tracing::warn!("node upgrade {op}: {why}; going back to {}", old.display());
    let back = if svc.supervised() {
        svc.update(old)
    } else {
        svc.stop()
            .and_then(|_| svc.update(old))
            .and_then(|_| svc.start())
    };
    match back {
        Ok(()) => set_phase(home, r, "rolled_back", Some(why), Some(rb_failure)),
        Err(e) => {
            let msg = format!("{why}; going back failed too: {e:#}");
            let mut f = NodeUpgradeFailure::new(
                NodeUpgradeStep::Switching,
                NodeUpgradeFailureCode::NodeFailed,
                true,
            );
            f.detail = Some(msg.clone());
            set_phase(home, r, "failed", Some(msg), Some(f));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn stage_release(
        home: &Path,
        cfg: &UpgradeDownloadConfig,
        u: &NodeUpgrade,
    ) -> Result<PathBuf, StageError> {
        // Keep `_tx` alive across the await because `await_or_cancel` treats a closed channel as
        // cancelled.
        let (_tx, cancel_rx) = tokio::sync::watch::channel(false);
        match stage_release_with_cancel(home, cfg, u, cancel_rx).await? {
            StageOutcome::Staged(dir) => Ok(dir),
            StageOutcome::Abandoned => {
                unreachable!("unexpected StageOutcome::Abandoned without cancel signal")
            }
        }
    }

    fn build(v: &str) -> BuildIdentity {
        BuildIdentity {
            version: v.into(),
            commit: "a".repeat(40),
            target: env!("STEVE_BUILD_TARGET").into(),
        }
    }

    fn request(op: &str, v: &str, bytes: &[u8]) -> NodeUpgrade {
        NodeUpgrade {
            operation: OperationId::new(op).unwrap(),
            build: build(v),
            artifact: ArtifactId::new("node-upgrade-1").unwrap(),
            size: bytes.len() as u64,
            sha256: hex::encode(Sha256::digest(bytes)),
            health_secs: 1,
        }
    }

    /// A release archive whose `bin/steve-node --build-info` says `info`.
    fn archive(version: &str, info: &str, extra: Option<(&str, tar::EntryType)>) -> Vec<u8> {
        let cli = format!("#!/bin/sh\nprintf '%s\\n' '{info}'\n");
        package(version, info, Some((&cli, 0o755)), false, extra)
    }

    fn package(
        version: &str,
        info: &str,
        cli: Option<(&str, u32)>,
        promised: bool,
        extra: Option<(&str, tar::EntryType)>,
    ) -> Vec<u8> {
        let mut b = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let mut add = |name: &str, data: &[u8], mode: u32| {
            let mut h = tar::Header::new_ustar();
            h.set_size(data.len() as u64);
            h.set_mode(mode);
            h.set_entry_type(tar::EntryType::Regular);
            b.append_data(&mut h, name, data).unwrap();
        };
        let mut manifest =
            serde_json::json!({"format_version":1,"version":version,"commit":"a".repeat(40)});
        if promised {
            manifest["cli_protocol"] = 2.into();
        }
        add("release.json", manifest.to_string().as_bytes(), 0o644);
        add(
            "bin/steve-node",
            format!("#!/bin/sh\necho '{info}'\n").as_bytes(),
            0o755,
        );
        if let Some((script, mode)) = cli {
            add("bin/steve", script.as_bytes(), mode);
        }
        if let Some((name, kind)) = extra {
            let mut h = tar::Header::new_ustar();
            h.set_size(0);
            h.set_entry_type(kind);
            h.set_link_name("/etc/passwd").unwrap();
            h.set_mode(0o644);
            b.append_data(&mut h, name, &[][..]).unwrap();
        }
        b.into_inner().unwrap().finish().unwrap()
    }

    fn info(v: &str) -> String {
        serde_json::json!({"version":v,"commit":"a".repeat(40),"target":env!("STEVE_BUILD_TARGET")})
            .to_string()
    }

    #[derive(Clone, Debug)]
    struct RecordedReq {
        method: String,
        path: String,
        headers: std::collections::HashMap<String, String>,
        body: Vec<u8>,
    }

    const TEST_HTTP_READ_POLL: Duration = Duration::from_millis(200);
    const TEST_HTTP_READ_TIMEOUT: Duration = Duration::from_secs(5);
    const TEST_SYNC_WAIT_TIMEOUT: Duration = Duration::from_secs(15);

    struct HttpTestServer {
        url: String,
        requests: Arc<Mutex<Vec<RecordedReq>>>,
        stop: Arc<AtomicBool>,
        shutdown: Arc<(Mutex<bool>, std::sync::Condvar)>,
        workers: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for HttpTestServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            *self.shutdown.0.lock().unwrap() = true;
            self.shutdown.1.notify_all();
            let _ = std::net::TcpStream::connect(self.url.trim_start_matches("http://"));
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
            let mut first_panic = None;
            let workers: Vec<_> = self.workers.lock().unwrap().drain(..).collect();
            for w in workers {
                if let Err(payload) = w.join()
                    && first_panic.is_none()
                {
                    first_panic = Some(payload);
                }
            }
            if let Some(payload) = first_panic
                && !std::thread::panicking()
            {
                std::panic::resume_unwind(payload);
            }
        }
    }

    fn read_http_request(
        stream: &mut std::net::TcpStream,
        stop: &AtomicBool,
    ) -> Option<RecordedReq> {
        let deadline = std::time::Instant::now() + TEST_HTTP_READ_TIMEOUT;
        let _ = stream.set_read_timeout(Some(TEST_HTTP_READ_POLL));
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let head_end = loop {
            match stream.read(&mut tmp) {
                Ok(0) => return None,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if stop.load(Ordering::Acquire) || std::time::Instant::now() >= deadline {
                        return None;
                    }
                }
                Err(_) => return None,
            }
        };
        let head = String::from_utf8_lossy(&buf[..head_end]);
        let mut lines = head.split("\r\n");
        let first = lines.next()?;
        let mut parts = first.split_whitespace();
        let method = parts.next()?.to_string();
        let path = parts.next()?.to_string();
        let mut headers = std::collections::HashMap::new();
        for line in lines {
            if line.is_empty() {
                continue;
            }
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let content_len = headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = buf[head_end..].to_vec();
        while body.len() < content_len {
            let n = match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if stop.load(Ordering::Acquire) || std::time::Instant::now() >= deadline {
                        return None;
                    }
                    continue;
                }
                Err(_) => break,
            };
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(content_len);
        let _ = stream.set_read_timeout(Some(TEST_HTTP_READ_TIMEOUT));
        Some(RecordedReq {
            method,
            path,
            headers,
            body,
        })
    }

    fn start_http_server<F>(handler: F) -> HttpTestServer
    where
        F: Fn(usize, &RecordedReq, &mut std::net::TcpStream) + Send + Sync + 'static,
    {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_ref = Arc::clone(&requests);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_ref = Arc::clone(&stop);
        let shutdown = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let workers = Arc::new(Mutex::new(Vec::<std::thread::JoinHandle<()>>::new()));
        let workers_ref = Arc::clone(&workers);
        let handler = Arc::new(handler);
        let next_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let join = std::thread::spawn(move || {
            while !stop_ref.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if stop_ref.load(Ordering::Acquire) {
                    break;
                }
                let handler = Arc::clone(&handler);
                let reqs_ref = Arc::clone(&reqs_ref);
                let stop_w = Arc::clone(&stop_ref);
                let next_idx = Arc::clone(&next_idx);
                let w = std::thread::spawn(move || {
                    let Some(req) = read_http_request(&mut stream, &stop_w) else {
                        return;
                    };
                    let cur_idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    reqs_ref.lock().unwrap().push(req.clone());
                    handler(cur_idx, &req, &mut stream);
                });
                workers_ref.lock().unwrap().push(w);
            }
        });
        HttpTestServer {
            url: format!("http://{addr}"),
            requests,
            stop,
            shutdown,
            workers,
            join: Some(join),
        }
    }

    fn write_archive_response(
        stream: &mut std::net::TcpStream,
        req: &RecordedReq,
        payload: &[u8],
        sha: &str,
        cap_first_send: Option<usize>,
    ) {
        let etag = format!("\"{sha}\"");
        let range = req
            .headers
            .get("range")
            .and_then(|r| r.strip_prefix("bytes="))
            .and_then(|r| r.strip_suffix('-'))
            .and_then(|s| s.parse::<usize>().ok());
        let if_range_ok = req
            .headers
            .get("if-range")
            .is_none_or(|ir| ir.trim() == etag);
        let (status_line, start, end, include_cr) = if if_range_ok
            && let Some(s) = range
            && s < payload.len()
        {
            ("HTTP/1.1 206 Partial Content", s, payload.len() - 1, true)
        } else if let Some(s) = range
            && if_range_ok
            && s >= payload.len()
        {
            let h = format!(
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = stream.write_all(h.as_bytes());
            return;
        } else {
            ("HTTP/1.1 200 OK", 0, payload.len() - 1, false)
        };
        let total = payload.len();
        let len = end - start + 1;
        let mut head = format!(
            "{status_line}\r\nContent-Type: application/gzip\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nContent-Length: {len}\r\nConnection: close\r\n"
        );
        if include_cr {
            head.push_str(&format!("Content-Range: bytes {start}-{end}/{total}\r\n"));
        }
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes());
        let slice = &payload[start..=end];
        let to_write = cap_first_send.map_or(slice.len(), |c| c.min(slice.len()));
        let _ = stream.write_all(&slice[..to_write]);
        let _ = stream.flush();
    }

    fn dl_cfg(url: &str, id: &Identity) -> UpgradeDownloadConfig {
        UpgradeDownloadConfig {
            hub_url: url.to_string(),
            hub_id: "hub_test".into(),
            node_id: "node_test".into(),
            pin: None,
            plain_ok: true,
            identity: Arc::new(Identity::from_seed(id_seed_of(id))),
            timing: DownloadTiming {
                connect_timeout: Duration::from_secs(10),
                read_timeout: Duration::from_secs(10),
                stall_patience: Duration::from_secs(30),
                backoff_initial: Duration::from_millis(10),
                backoff_max: Duration::from_millis(30),
                progress_interval: Duration::from_secs(3600),
            },
            tailcat_program: None,
        }
    }

    fn test_identity() -> (Identity, [u8; 32]) {
        let seed = [11u8; 32];
        (Identity::from_seed(seed), seed)
    }

    fn id_seed_of(_: &Identity) -> [u8; 32] {
        [11u8; 32]
    }

    #[tokio::test]
    async fn a_checked_release_is_staged_beside_the_current_one() {
        let home = tempfile::tempdir().unwrap();
        let bytes = archive("1.2.3", &info("1.2.3"), None);
        let u = request("nup_1", "1.2.3", &bytes);
        let sha = u.sha256.clone();
        let (id, _) = test_identity();
        let payload = bytes.clone();
        let srv = start_http_server(move |_idx, req, stream| {
            if req.path == "/node/upgrades/nup_1/progress" {
                assert_eq!(req.method, "POST");
                let _ = stream.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let _ = stream.flush();
                return;
            }
            assert_eq!(req.method, "GET");
            assert_eq!(req.path, "/node/upgrades/nup_1");
            write_archive_response(stream, req, &payload, &sha, None);
        });
        let cfg = dl_cfg(&srv.url, &id);
        let dir = stage_release(home.path(), &cfg, &u).await.unwrap();
        assert_eq!(dir, home.path().join("releases/1.2.3"));
        assert!(dir.join("bin/steve-node").is_file());
        assert!(dir.join("bin/steve").is_file());
        // nothing left behind
        let left: Vec<_> = std::fs::read_dir(home.path().join("releases"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, vec![std::ffi::OsString::from("1.2.3")]);
    }

    #[tokio::test]
    async fn a_cli_is_staged_with_the_node_and_must_report_the_same_build() {
        let home = tempfile::tempdir().unwrap();
        let cli = format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", info("1.2.3"));
        let bytes = package("1.2.3", &info("1.2.3"), Some((&cli, 0o755)), true, None);
        let u = request("nup_cli", "1.2.3", &bytes);
        let sha = u.sha256.clone();
        let (id, _) = test_identity();
        let payload = bytes.clone();
        let srv = start_http_server(move |_idx, req, stream| {
            write_archive_response(stream, req, &payload, &sha, None);
        });
        let cfg = dl_cfg(&srv.url, &id);
        let dir = stage_release(home.path(), &cfg, &u).await.unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("bin/steve")).unwrap(), cli);
        assert!(dir.join("bin/steve-node").is_file());
        // A retry cannot overwrite an existing release, including its CLI.
        let again = stage_release(home.path(), &cfg, &u).await.unwrap();
        assert_ne!(again, dir);
        assert_eq!(
            std::fs::read(dir.join("bin/steve")).unwrap(),
            std::fs::read(again.join("bin/steve")).unwrap()
        );
    }

    #[tokio::test]
    async fn a_promised_or_present_cli_cannot_be_missing_corrupt_or_from_another_release() {
        let good = format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", info("1.2.3"));
        let other = format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", info("9.9.9"));
        let home = tempfile::tempdir().unwrap();
        let (id, _) = test_identity();
        for (index, (cli, promised, why)) in [
            (None, true, "missing bin/steve"),
            (
                Some((other.as_str(), 0o755)),
                true,
                "bin/steve is not the offered build",
            ),
            (
                Some((other.as_str(), 0o755)),
                false,
                "bin/steve is not the offered build",
            ),
            (
                Some((good.as_str(), 0o644)),
                true,
                "bin/steve is not an executable",
            ),
            (
                Some(("#!/bin/sh\nexit 9\n", 0o755)),
                true,
                "bin/steve --build-info failed",
            ),
            (
                Some(("#!/bin/sh\nprintf broken\n", 0o755)),
                true,
                "bin/steve --build-info",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let bytes = package("1.2.3", &info("1.2.3"), cli, promised, None);
            let u = request(&format!("nup_bad_cli_{index}"), "1.2.3", &bytes);
            let sha = u.sha256.clone();
            let payload = bytes.clone();
            let srv = start_http_server(move |_idx, req, stream| {
                write_archive_response(stream, req, &payload, &sha, None);
            });
            let cfg = dl_cfg(&srv.url, &id);
            let error = stage_release(home.path(), &cfg, &u).await.unwrap_err();
            assert_eq!(error.failure.code, NodeUpgradeFailureCode::UnpackFailed);
            assert!(error.message.contains(why), "{why}: {}", error.message);
            assert_eq!(
                std::fs::read_dir(home.path().join("releases"))
                    .unwrap()
                    .count(),
                0
            );
        }
    }

    #[tokio::test]
    async fn a_wrong_hash_size_build_or_entry_is_refused_and_cleaned_up() {
        let home = tempfile::tempdir().unwrap();
        let good = archive("1.2.3", &info("1.2.3"), None);
        let (id, _) = test_identity();
        let cases: Vec<(NodeUpgrade, Vec<u8>, &str, NodeUpgradeFailureCode)> = vec![
            {
                let mut u = request("nup_hash", "1.2.3", &good);
                u.sha256 = "0".repeat(64);
                (
                    u,
                    good.clone(),
                    "SHA256",
                    NodeUpgradeFailureCode::ChecksumMismatch,
                )
            },
            {
                let mut u = request("nup_size", "1.2.3", &good);
                u.size += 1;
                (
                    u,
                    good.clone(),
                    "size",
                    NodeUpgradeFailureCode::SizeMismatch,
                )
            },
            {
                // the binary says another build than the manifest and the offer
                let bytes = archive("1.2.3", &info("9.9.9"), None);
                (
                    request("nup_bin", "1.2.3", &bytes),
                    bytes,
                    "not the offered build",
                    NodeUpgradeFailureCode::UnpackFailed,
                )
            },
            {
                let bytes = archive(
                    "1.2.3",
                    &info("1.2.3"),
                    Some(("bin/x", tar::EntryType::Symlink)),
                );
                (
                    request("nup_link", "1.2.3", &bytes),
                    bytes,
                    "not a plain file",
                    NodeUpgradeFailureCode::UnpackFailed,
                )
            },
        ];
        for (u, bytes, why, expected_code) in cases {
            let expected_sha = u.sha256.clone();
            let srv = start_http_server(move |_idx, req, stream| {
                write_archive_response(stream, req, &bytes, &expected_sha, None);
            });
            let cfg = dl_cfg(&srv.url, &id);
            let e = stage_release(home.path(), &cfg, &u).await.unwrap_err();
            assert_eq!(e.failure.code, expected_code, "msg={}", e.message);
            assert!(e.message.contains(why), "{why}: {}", e.message);
        }
        assert_eq!(
            std::fs::read_dir(home.path().join("releases"))
                .unwrap()
                .count(),
            0,
            "a refused archive leaves nothing"
        );
    }

    #[tokio::test]
    async fn another_operations_grant_is_not_this_ones() {
        let home = tempfile::tempdir().unwrap();
        let bytes = archive("1.2.3", &info("1.2.3"), None);
        let u = request("nup_1", "1.2.3", &bytes);
        let (id, _) = test_identity();
        let pubkey = id.public();
        let srv = start_http_server(move |_idx, req, stream| {
            // Only accepts operation "nup_other"; rejects "nup_1" cleanly with 403.
            let at = req
                .headers
                .get(identity::UPGRADE_FETCH_AT_HEADER)
                .unwrap()
                .parse::<i64>()
                .unwrap();
            let sig =
                hex::decode(req.headers.get(identity::UPGRADE_FETCH_SIG_HEADER).unwrap()).unwrap();
            let expected =
                identity::upgrade_fetch_message("hub_test", "node_test", "nup_other", at);
            assert!(!identity::verify(&pubkey, &expected, &sig));
            let _ = stream.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });
        let cfg = dl_cfg(&srv.url, &id);
        let e = stage_release(home.path(), &cfg, &u).await.unwrap_err();
        assert_eq!(e.failure.code, NodeUpgradeFailureCode::AuthRefused);
        assert!(e.message.contains("403"), "{}", e.message);
        // 403 is terminal: zero retries.
        assert_eq!(srv.requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn only_this_targets_other_release_is_taken() {
        let me = build("1.0.0");
        let u = request("nup_1", "1.0.0", b"x");
        assert!(check_request(&me, &u).is_err(), "the same build");
        let mut other = request("nup_1", "1.1.0", b"x");
        assert!(check_request(&me, &other).is_ok());
        other.build.target = "riscv64-unknown-none".into();
        assert!(check_request(&me, &other).is_err(), "another platform");
        let mut v = request("nup_1", "1.1", b"x");
        v.build.version = "1.1".into();
        assert!(check_request(&me, &v).is_err(), "not a release version");
        assert!(op_name(&OperationId::new("..").unwrap()).is_err());
        assert!(op_name(&OperationId::new("a:b").unwrap()).is_err());
    }

    #[test]
    fn persisted_upgrade_errors_fit_status_frames_without_splitting_utf8() {
        use steve_node_api::upgrade_v1 as v1;
        let home = tempfile::tempdir().unwrap();
        let request = request("nup_error", "1.2.3", b"unused");
        let mut record = Record {
            state: NodeUpgradeState {
                operation: request.operation.clone(),
                phase: "staging".into(),
                version: "1.2.3".into(),
                previous: Some("1.1.0".into()),
                error: None,
                failure: None,
                updated: Timestamp(1),
            },
            request,
            release: None,
            previous_release: None,
        };
        for detail in [
            format!("{}中文", "x".repeat(2047)),
            "错误🙂".repeat(v1::MAX_FRAME),
        ] {
            set_phase(
                home.path(),
                &mut record,
                "failed",
                Some(detail.clone()),
                None,
            );
            let saved = load(home.path(), "nup_error").unwrap().unwrap();
            let clipped = saved.state.error.as_ref().unwrap();
            assert!(clipped.len() <= 2048);
            assert!(detail.starts_with(clipped));
            assert_eq!(saved.state.error, record.state.error);
            let state = v1::StatusResponse::try_from(saved.state).unwrap();
            let response = v1::Frame {
                v: 1,
                t: v1::Kind::Res,
                id: "status".into(),
                re: Some("request".into()),
                m: String::new(),
                generation: 7,
                p: serde_json::to_value(v1::Outcome::Ok(serde_json::to_value(state).unwrap()))
                    .unwrap(),
            };
            assert!(response.encode().unwrap().len() <= v1::MAX_FRAME);
        }
    }

    #[tokio::test]
    async fn switching_a_staged_older_release_is_refused_before_service_or_record_changes() {
        let home = tempfile::tempdir().unwrap();
        let request = request("nup_older", "1.9.0", b"unused");
        let record = Record {
            state: NodeUpgradeState {
                operation: request.operation.clone(),
                phase: "staged".into(),
                version: "1.9.0".into(),
                previous: Some("1.10.0".into()),
                error: None,
                failure: None,
                updated: Timestamp(1),
            },
            request,
            release: Some(home.path().join("releases/older")),
            previous_release: None,
        };
        save(home.path(), &record).unwrap();
        let upgrader = ServiceUpgrader {
            home: home.path().into(),
            build: build("1.10.0"),
            release: home.path().join("releases/current"),
            lock: Arc::new(tokio::sync::Mutex::new(())),
            staging_cancels: Arc::new(Mutex::new(HashMap::new())),
        };
        let root = home.path();
        let node = LocalNode::open(steve_node::NodeConfig {
            node: NodeId::new("fixture").unwrap(),
            home: root.join("journal"),
            roots: vec![],
            capacity: Capacity {
                sessions: 0,
                jobs: 0,
                execs: 0,
            },
            storage: Default::default(),
            ceiling: Default::default(),
            acp: steve_acp::AcpConfig {
                adapters: Default::default(),
                declared: Default::default(),
                node: "/usr/bin/false".into(),
                claude_executable: "/usr/bin/false".into(),
                claude_config_dir: None,
                steve_home: root.join("steve"),
                codex_home: root.join("codex"),
                user_home: root.into(),
                version: "test".into(),
            },
        })
        .unwrap();
        for force in [false, true] {
            let error = upgrader
                .switch(
                    &node,
                    UpgradeSwitch {
                        operation: record.request.operation.clone(),
                        abandon: false,
                        force,
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(error.code, Code::Invalid);
            assert!(
                error
                    .reason
                    .unwrap()
                    .is(steve_node_api::NodeReason::Downgrade)
            );
            let after = load(root, "nup_older").unwrap().unwrap();
            assert_eq!(after.state.phase, "staged");
            assert!(after.previous_release.is_none());
            assert_eq!(after.state.updated, Timestamp(1));
        }
        node.shutdown().await;
    }

    /// The service as a test drives it: `link` says whether the release started links.
    struct Fake {
        home: PathBuf,
        op: String,
        calls: Vec<String>,
        links: bool,
        supervised: bool,
        current: PathBuf,
    }

    impl Fake {
        fn report_link(&self) {
            if self.links && self.current.ends_with("new") {
                let mut r = load(&self.home, &self.op).unwrap().unwrap();
                set_phase(&self.home, &mut r, "linked", None, None);
            }
        }
    }

    impl ServiceOps for Fake {
        fn supervised(&self) -> bool {
            self.supervised
        }
        fn stop(&mut self) -> anyhow::Result<()> {
            self.calls.push("stop".into());
            Ok(())
        }
        fn update(&mut self, release: &Path) -> anyhow::Result<()> {
            self.calls.push(format!("update {}", release.display()));
            self.current = release.to_owned();
            if self.supervised {
                self.report_link();
            }
            Ok(())
        }
        fn start(&mut self) -> anyhow::Result<()> {
            self.calls.push("start".into());
            // the started release links (as `note_linked` would mark it)
            self.report_link();
            Ok(())
        }
    }

    fn switching(home: &Path, op: &str) {
        let u = request(op, "1.2.3", b"x");
        let r = Record {
            state: NodeUpgradeState {
                operation: u.operation.clone(),
                phase: "switching".into(),
                version: "1.2.3".into(),
                previous: Some("1.0.0".into()),
                error: None,
                failure: None,
                updated: Timestamp(now()),
            },
            request: u,
            release: Some(home.join("releases/new")),
            previous_release: Some(home.join("releases/old")),
        };
        save(home, &r).unwrap();
    }

    #[test]
    fn a_switch_that_links_succeeds() {
        for supervised in [false, true] {
            let home = tempfile::tempdir().unwrap();
            switching(home.path(), "nup_ok");
            let mut svc = Fake {
                home: home.path().into(),
                op: "nup_ok".into(),
                calls: vec![],
                links: true,
                supervised,
                current: home.path().join("releases/old"),
            };
            let s = run_switch(home.path(), "nup_ok", &mut svc, Duration::from_millis(10)).unwrap();
            assert_eq!(s.phase, "succeeded");
            let update = format!("update {}", home.path().join("releases/new").display());
            let expected = if supervised {
                vec![update]
            } else {
                vec!["stop".into(), update, "start".into()]
            };
            assert_eq!(svc.calls, expected);
            // done once: asked again, the helper changes nothing
            assert!(
                run_switch(home.path(), "nup_ok", &mut svc, Duration::from_millis(10)).is_err()
            );
        }
    }

    #[test]
    fn a_switch_that_never_links_goes_back_to_the_previous_release() {
        for supervised in [false, true] {
            let home = tempfile::tempdir().unwrap();
            switching(home.path(), "nup_back");
            let old = home.path().join("releases/old");
            let mut svc = Fake {
                home: home.path().into(),
                op: "nup_back".into(),
                calls: vec![],
                links: false,
                supervised,
                current: old.clone(),
            };
            let s =
                run_switch(home.path(), "nup_back", &mut svc, Duration::from_millis(10)).unwrap();
            assert_eq!(s.phase, "rolled_back");
            assert!(s.error.unwrap().contains("did not link"));
            assert_eq!(svc.current, old);
            if supervised {
                assert_eq!(
                    svc.calls,
                    [
                        format!("update {}", home.path().join("releases/new").display()),
                        format!("update {}", old.display()),
                    ]
                );
            } else {
                assert_eq!(svc.calls.last().unwrap(), "start");
            }
        }
    }

    #[test]
    fn macos_upgrade_advertises_only_the_registered_signed_boot_runtime() {
        let release = tempfile::tempdir().unwrap();
        let bin = release.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let exe = bin.join("steve-node");
        std::fs::write(&exe, b"fixture").unwrap();
        let legacy = serde_json::json!({ "release": release.path() });
        let unsigned_boot = serde_json::json!({
            "boot_release": release.path(), "code_requirement": null
        });
        let boot = serde_json::json!({
            "boot_release": release.path(),
            "code_requirement": "identifier \"io.github.infranite.steve.node\" and certificate leaf = H\"0123456789abcdef0123456789abcdef01234567\""
        });
        assert!(service_release_for(&legacy, &exe, true, true).is_none());
        assert!(service_release_for(&unsigned_boot, &exe, true, true).is_none());
        assert!(service_release_for(&boot, &exe, true, false).is_none());
        assert_eq!(
            service_release_for(&boot, &exe, true, true),
            release.path().canonicalize().ok()
        );
    }

    #[test]
    fn a_restart_settles_what_it_left_unfinished() {
        let home = tempfile::tempdir().unwrap();
        let me = build("1.2.3");
        switching(home.path(), "nup_old");
        let mut r = load(home.path(), "nup_old").unwrap().unwrap();
        r.state.updated = Timestamp(now() - STRANDED - 60_000);
        save(home.path(), &r).unwrap();
        let mut staging = r.clone();
        staging.state.operation = OperationId::new("nup_staging").unwrap();
        staging.request.operation = staging.state.operation.clone();
        staging.state.phase = "staging".into();
        save(home.path(), &staging).unwrap();
        settle(home.path(), &me);
        assert_eq!(
            load(home.path(), "nup_old").unwrap().unwrap().state.phase,
            "succeeded"
        );
        assert_eq!(
            load(home.path(), "nup_staging")
                .unwrap()
                .unwrap()
                .state
                .phase,
            "failed"
        );
    }

    #[test]
    fn read_stall_and_backoff_stay_well_under_ten_minute_patience() {
        assert!(crate::dial::DOWNLOAD_READ_TIMEOUT + BACKOFF_MAX < identity::UPGRADE_STAGE_STALL);
        assert!(identity::UPGRADE_PROGRESS_REPORT_INTERVAL > identity::UPGRADE_HTTP_RATE_LIMIT_PER);
    }

    struct CondvarNotifyGuard(Arc<(Mutex<bool>, std::sync::Condvar)>);
    impl Drop for CondvarNotifyGuard {
        fn drop(&mut self) {
            *self.0.0.lock().unwrap() = true;
            self.0.1.notify_all();
        }
    }

    fn wait_until_ready_or_shutdown(
        signal: &Arc<(Mutex<bool>, std::sync::Condvar)>,
        shutdown: &Arc<(Mutex<bool>, std::sync::Condvar)>,
        timeout: Duration,
    ) -> bool {
        let mut guard = signal.0.lock().unwrap();
        let deadline = std::time::Instant::now() + timeout;
        while !*guard && !*shutdown.0.lock().unwrap() {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            let (g, _) = signal
                .1
                .wait_timeout(guard, left.min(Duration::from_millis(200)))
                .unwrap();
            guard = g;
        }
        *guard
    }

    async fn wait_ready_or_task_exit<T: std::fmt::Debug>(
        ready: &tokio::sync::Notify,
        handle: &mut tokio::task::JoinHandle<T>,
    ) {
        tokio::select! {
            () = ready.notified() => {}
            res = &mut *handle => {
                panic!("stage_release exited before reaching sync point: {res:?}");
            }
            () = tokio::time::sleep(TEST_SYNC_WAIT_TIMEOUT) => {
                panic!("timed out after {TEST_SYNC_WAIT_TIMEOUT:?} waiting for server sync point");
            }
        }
    }

    #[tokio::test]
    async fn interrupted_http_download_resumes_from_partial_with_range_and_if_range_and_reports_progress()
     {
        let home = tempfile::tempdir().unwrap();
        let bytes = archive("1.2.3", &info("1.2.3"), None);
        let cut = bytes.len() / 2;
        assert!(cut > 0 && cut < bytes.len());
        let u = request("nup_resume", "1.2.3", &bytes);
        let sha = u.sha256.clone();
        let (id, _) = test_identity();
        let pubkey = id.public();
        let payload = bytes.clone();
        let saw_progress = Arc::new(Mutex::new(Vec::<u64>::new()));
        let saw_prog_ref = Arc::clone(&saw_progress);
        let get_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let srv = start_http_server(move |_idx, req, stream| {
            let at = req
                .headers
                .get(identity::UPGRADE_FETCH_AT_HEADER)
                .unwrap()
                .parse::<i64>()
                .unwrap();
            let sig =
                hex::decode(req.headers.get(identity::UPGRADE_FETCH_SIG_HEADER).unwrap()).unwrap();
            if req.path == "/node/upgrades/nup_resume" {
                let msg =
                    identity::upgrade_fetch_message("hub_test", "node_test", "nup_resume", at);
                assert!(identity::verify(&pubkey, &msg, &sig));
                let cur_get = get_idx.fetch_add(1, Ordering::Relaxed);
                if cur_get == 0 {
                    assert!(!req.headers.contains_key("range"));
                    write_archive_response(stream, req, &payload, &sha, Some(cut));
                } else {
                    assert_eq!(
                        req.headers.get("range").map(String::as_str),
                        Some(format!("bytes={cut}-").as_str())
                    );
                    assert_eq!(
                        req.headers.get("if-range").map(String::as_str),
                        Some(format!("\"{sha}\"").as_str())
                    );
                    write_archive_response(stream, req, &payload, &sha, None);
                }
            } else if req.path == "/node/upgrades/nup_resume/progress" {
                let v: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                let rec = v["received"].as_u64().unwrap();
                let msg = identity::upgrade_progress_message(
                    "hub_test",
                    "node_test",
                    "nup_resume",
                    at,
                    rec,
                );
                assert!(identity::verify(&pubkey, &msg, &sig));
                saw_prog_ref.lock().unwrap().push(rec);
                let _ = stream.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            } else {
                panic!("unexpected path {}", req.path);
            }
        });
        let mut cfg = dl_cfg(&srv.url, &id);
        cfg.timing.progress_interval = Duration::ZERO;
        let dir = stage_release(home.path(), &cfg, &u).await.unwrap();
        assert_eq!(dir, home.path().join("releases/1.2.3"));
        assert!(!partial_path(&home.path().join("releases"), &u.sha256).exists());
        let prog = saw_progress.lock().unwrap().clone();
        assert!(!prog.is_empty());
        assert_eq!(prog.iter().copied().max(), Some(bytes.len() as u64));
    }

    #[tokio::test]
    async fn new_operation_for_same_build_resumes_preserved_partial_file() {
        let home = tempfile::tempdir().unwrap();
        let bytes = archive("1.2.4", &info("1.2.4"), None);
        let cut = bytes.len() / 3;
        let (id, _) = test_identity();

        // First operation stalls after saving `cut` bytes and keeps `.partial-<sha256>`.
        let u1 = request("nup_first", "1.2.4", &bytes);
        let partial = partial_path(&home.path().join("releases"), &u1.sha256);
        let p1 = bytes.clone();
        let sha1 = u1.sha256.clone();
        let get_idx1 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ready1 = Arc::new(tokio::sync::Notify::new());
        let ready1_srv = Arc::clone(&ready1);
        let dummy_wait1 = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let srv1_shutdown = Arc::new(Mutex::new(None::<Arc<(Mutex<bool>, std::sync::Condvar)>>));
        let srv1_shutdown_ref = Arc::clone(&srv1_shutdown);
        let srv1 = start_http_server(move |_idx, req, stream| {
            let cur_get = get_idx1.fetch_add(1, Ordering::Relaxed);
            if cur_get == 0 {
                write_archive_response(stream, req, &p1, &sha1, Some(cut));
            } else if cur_get == 1 {
                assert_eq!(
                    req.headers.get("range").map(String::as_str),
                    Some(format!("bytes={cut}-").as_str())
                );
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            } else {
                ready1_srv.notify_one();
                if let Some(sd) = srv1_shutdown_ref.lock().unwrap().as_ref() {
                    let _ = wait_until_ready_or_shutdown(&dummy_wait1, sd, Duration::from_secs(15));
                }
            }
        });
        *srv1_shutdown.lock().unwrap() = Some(Arc::clone(&srv1.shutdown));
        let mut cfg1 = dl_cfg(&srv1.url, &id);
        cfg1.timing.read_timeout = Duration::from_secs(700);
        cfg1.timing.stall_patience = identity::UPGRADE_STAGE_STALL;
        cfg1.timing.backoff_initial = Duration::from_millis(5);
        cfg1.timing.backoff_max = Duration::from_secs(60);
        let home1 = home.path().to_path_buf();
        let u1_task = u1.clone();
        let mut handle = tokio::spawn(async move { stage_release(&home1, &cfg1, &u1_task).await });
        wait_ready_or_task_exit(&ready1, &mut handle).await;
        tokio::time::pause();
        tokio::time::advance(identity::UPGRADE_STAGE_STALL + Duration::from_secs(1)).await;
        let err1 = handle.await.unwrap().unwrap_err();
        tokio::time::resume();
        drop(srv1);

        assert_eq!(err1.failure.code, NodeUpgradeFailureCode::DownloadStall);
        assert_eq!(err1.failure.offset, Some(cut as u64));
        assert!(
            err1.failure
                .duration_ms
                .is_some_and(|ms| ms >= duration_ms_u64(identity::UPGRADE_STAGE_STALL)),
            "duration_ms={:?}",
            err1.failure.duration_ms
        );
        assert_eq!(
            err1.failure.transient_error,
            Some(NodeUpgradeTransientError::ServerError)
        );
        assert!(partial.is_file(), "partial must stay after stall");
        assert_eq!(std::fs::metadata(&partial).unwrap().len(), cut as u64);
        assert_eq!(
            std::fs::metadata(&partial).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Second operation for the same SHA256 resumes right at `cut`.
        let u2 = request("nup_second", "1.2.4", &bytes);
        let p2 = bytes.clone();
        let sha2 = u2.sha256.clone();
        let srv2 = start_http_server(move |_idx, req, stream| {
            if req.path == "/node/upgrades/nup_second" {
                assert_eq!(
                    req.headers.get("range").map(String::as_str),
                    Some(format!("bytes={cut}-").as_str())
                );
                write_archive_response(stream, req, &p2, &sha2, None);
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let cfg2 = dl_cfg(&srv2.url, &id);
        let staged = stage_release(home.path(), &cfg2, &u2).await.unwrap();
        assert!(staged.join("bin/steve-node").is_file());
        assert!(!partial.exists(), "successful stage removes .partial");
    }

    #[tokio::test]
    async fn corrupted_and_oversized_partials_are_discarded_with_typed_errors() {
        let home = tempfile::tempdir().unwrap();
        let bytes = archive("1.2.5", &info("1.2.5"), None);
        let u = request("nup_corrupt_p", "1.2.5", &bytes);
        let releases = home.path().join("releases");
        std::fs::create_dir_all(&releases).unwrap();
        let partial = partial_path(&releases, &u.sha256);
        let (id, _) = test_identity();

        // 1a. Corrupt partial prefix before offset N -> retry once from offset 0 recovers cleanly.
        let cut = bytes.len() / 2;
        let mut bad_prefix = bytes[..cut].to_vec();
        bad_prefix[0] ^= 0xff;
        std::fs::write(&partial, &bad_prefix).unwrap();
        let sha = u.sha256.clone();
        let payload = bytes.clone();
        let ranges_prefix = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let rp_ref = Arc::clone(&ranges_prefix);
        let srv_recover = start_http_server(move |_idx, req, stream| {
            if req.path == "/node/upgrades/nup_corrupt_p" {
                rp_ref
                    .lock()
                    .unwrap()
                    .push(req.headers.get("range").cloned());
                write_archive_response(stream, req, &payload, &sha, None);
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let cfg_recover = dl_cfg(&srv_recover.url, &id);
        let recovered = stage_release(home.path(), &cfg_recover, &u).await.unwrap();
        assert!(recovered.join("bin/steve-node").is_file());
        assert!(!partial.exists());
        assert_eq!(
            ranges_prefix.lock().unwrap().clone(),
            vec![Some(format!("bytes={cut}-")), None]
        );
        std::fs::remove_dir_all(&recovered).unwrap();

        // 1b. Corrupt full-size cached partial -> deleted and redownloaded once cleanly.
        let mut bad_full = bytes.clone();
        bad_full[0] ^= 0xff;
        std::fs::write(&partial, &bad_full).unwrap();
        let recovered_full = stage_release(home.path(), &cfg_recover, &u).await.unwrap();
        assert!(recovered_full.join("bin/steve-node").is_file());
        assert!(!partial.exists());
        std::fs::remove_dir_all(&recovered_full).unwrap();

        // 1c. Server serving corrupted bytes after retry -> ChecksumMismatch deletes partial.
        std::fs::write(&partial, &bad_prefix).unwrap();
        let mut corrupted_server = bytes.clone();
        corrupted_server[0] ^= 0x55;
        let sha_bad = u.sha256.clone();
        let bad_srv_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let bad_srv_count_ref = Arc::clone(&bad_srv_count);
        let srv_bad = start_http_server(move |_idx, req, stream| {
            bad_srv_count_ref.fetch_add(1, Ordering::Relaxed);
            write_archive_response(stream, req, &corrupted_server, &sha_bad, None);
        });
        let cfg_bad = dl_cfg(&srv_bad.url, &id);
        let err = stage_release(home.path(), &cfg_bad, &u).await.unwrap_err();
        assert_eq!(err.failure.code, NodeUpgradeFailureCode::ChecksumMismatch);
        assert!(err.failure.expected_sha256.is_some());
        assert!(err.failure.actual_sha256.is_some());
        assert_eq!(bad_srv_count.load(Ordering::Relaxed), 2);
        assert!(!partial.exists(), "corrupt partial must be removed");

        // 2. Oversized partial -> SizeMismatch and deleted before any HTTP call.
        let mut oversized = bytes.clone();
        oversized.push(0x99);
        std::fs::write(&partial, &oversized).unwrap();
        let err_big = stage_release(home.path(), &cfg_bad, &u).await.unwrap_err();
        assert_eq!(err_big.failure.code, NodeUpgradeFailureCode::SizeMismatch);
        assert_eq!(bad_srv_count.load(Ordering::Relaxed), 2);
        assert!(!partial.exists());
    }

    #[tokio::test]
    async fn full_200_response_to_range_request_truncates_and_rewrites_cleanly() {
        let home = tempfile::tempdir().unwrap();
        let bytes = archive("1.2.6", &info("1.2.6"), None);
        let u = request("nup_200_reset", "1.2.6", &bytes);
        let releases = home.path().join("releases");
        std::fs::create_dir_all(&releases).unwrap();
        let partial = partial_path(&releases, &u.sha256);
        let cut = bytes.len() / 2;
        std::fs::write(&partial, &bytes[..cut]).unwrap();
        let sha = u.sha256.clone();
        let payload = bytes.clone();
        let (id, _) = test_identity();
        let srv = start_http_server(move |_idx, req, stream| {
            if req.path == "/node/upgrades/nup_200_reset" {
                let body_head = format!(
                    "HTTP/1.1 200 OK\r\nETag: \"{sha}\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(body_head.as_bytes());
                let _ = stream.write_all(&payload);
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let cfg = dl_cfg(&srv.url, &id);
        let dir = stage_release(home.path(), &cfg, &u).await.unwrap();
        assert!(dir.join("bin/steve-node").is_file());
    }

    #[tokio::test]
    async fn repeated_reconnects_with_zero_new_bytes_cap_at_stall_patience() {
        let home = tempfile::tempdir().unwrap();
        let bytes = archive("1.2.7", &info("1.2.7"), None);
        let u = request("nup_zero_loop", "1.2.7", &bytes);
        let cut = 256usize.min(bytes.len() / 2);
        let releases = home.path().join("releases");
        std::fs::create_dir_all(&releases).unwrap();
        let partial = partial_path(&releases, &u.sha256);
        std::fs::write(&partial, &bytes[..cut]).unwrap();
        let (id, _) = test_identity();
        let ready = Arc::new(tokio::sync::Notify::new());
        let ready_srv = Arc::clone(&ready);
        let dummy_wait = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let srv_shutdown = Arc::new(Mutex::new(None::<Arc<(Mutex<bool>, std::sync::Condvar)>>));
        let srv_shutdown_ref = Arc::clone(&srv_shutdown);
        let srv = start_http_server(move |idx, _req, stream| {
            if idx < 2 {
                // Reconnects return 502 with zero new bytes.
                let _ = stream.write_all(
                    b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let _ = stream.flush();
            } else {
                ready_srv.notify_one();
                if let Some(sd) = srv_shutdown_ref.lock().unwrap().as_ref() {
                    let _ = wait_until_ready_or_shutdown(&dummy_wait, sd, Duration::from_secs(15));
                }
            }
        });
        *srv_shutdown.lock().unwrap() = Some(Arc::clone(&srv.shutdown));
        let mut cfg = dl_cfg(&srv.url, &id);
        cfg.timing.read_timeout = Duration::from_secs(700);
        cfg.timing.stall_patience = identity::UPGRADE_STAGE_STALL;
        cfg.timing.backoff_initial = Duration::from_millis(5);
        cfg.timing.backoff_max = Duration::from_secs(60);
        let home_dir = home.path().to_path_buf();
        let u_task = u.clone();
        let mut handle = tokio::spawn(async move { stage_release(&home_dir, &cfg, &u_task).await });
        wait_ready_or_task_exit(&ready, &mut handle).await;
        tokio::time::pause();
        tokio::time::advance(identity::UPGRADE_STAGE_STALL + Duration::from_secs(1)).await;
        let err = handle.await.unwrap().unwrap_err();
        tokio::time::resume();

        assert_eq!(err.failure.code, NodeUpgradeFailureCode::DownloadStall);
        assert_eq!(err.failure.offset, Some(cut as u64));
        assert!(
            err.failure
                .duration_ms
                .is_some_and(|ms| ms >= duration_ms_u64(identity::UPGRADE_STAGE_STALL)),
            "duration_ms={:?}",
            err.failure.duration_ms
        );
        assert_eq!(
            err.failure.transient_error,
            Some(NodeUpgradeTransientError::ServerError)
        );
        assert!(srv.requests.lock().unwrap().len() >= 2);
        assert!(partial.is_file(), "partial preserved on stall");
    }

    #[tokio::test]
    async fn conflict_409_clock_skew_403_and_redirect_are_terminal_without_retry() {
        let home = tempfile::tempdir().unwrap();
        let bytes = archive("1.2.8", &info("1.2.8"), None);
        let releases = home.path().join("releases");
        std::fs::create_dir_all(&releases).unwrap();
        let (id, _) = test_identity();

        // 1. HTTP 409 Conflict -> zero retries, typed StageConflict, partial preserved.
        let u409 = request("nup_409", "1.2.8", &bytes);
        let p409 = partial_path(&releases, &u409.sha256);
        std::fs::write(&p409, &bytes[..100]).unwrap();
        let srv409 = start_http_server(move |_idx, _req, stream| {
            let _ = stream.write_all(
                b"HTTP/1.1 409 Conflict\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbye",
            );
        });
        let cfg409 = dl_cfg(&srv409.url, &id);
        let e409 = stage_release(home.path(), &cfg409, &u409)
            .await
            .unwrap_err();
        assert_eq!(e409.failure.code, NodeUpgradeFailureCode::StageConflict);
        assert_eq!(srv409.requests.lock().unwrap().len(), 1);
        assert!(p409.is_file());

        // 2a. HTTP 403 UpgradeHttpRefusal::ClockSkew -> zero retries, typed ClockSkew + skew_ms.
        let srv_skew = start_http_server(move |_idx, _req, stream| {
            let body = serde_json::to_string(&identity::UpgradeHttpRefusal::ClockSkew {
                hub_ms: 1_700_000_000_000,
            })
            .unwrap();
            let resp = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });
        let cfg_skew = dl_cfg(&srv_skew.url, &id);
        let e_skew = stage_release(home.path(), &cfg_skew, &u409)
            .await
            .unwrap_err();
        assert_eq!(e_skew.failure.code, NodeUpgradeFailureCode::ClockSkew);
        assert!(
            e_skew.failure.skew_ms.is_some_and(|ms| ms < 0),
            "skew_ms={:?}",
            e_skew.failure.skew_ms
        );
        assert_eq!(srv_skew.requests.lock().unwrap().len(), 1);

        // 2b. HTTP 403 without structured refusal body -> typed AuthRefused, skew_ms None.
        let srv_auth = start_http_server(move |_idx, _req, stream| {
            let _ = stream.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });
        let cfg_auth = dl_cfg(&srv_auth.url, &id);
        let e_auth = stage_release(home.path(), &cfg_auth, &u409)
            .await
            .unwrap_err();
        assert_eq!(e_auth.failure.code, NodeUpgradeFailureCode::AuthRefused);
        assert_eq!(e_auth.failure.skew_ms, None);
        assert_eq!(srv_auth.requests.lock().unwrap().len(), 1);

        // 3. HTTP 302 redirect -> never followed, typed RedirectRefused, 1 request only.
        let srv_redir = start_http_server(move |_idx, _req, stream| {
            let _ = stream.write_all(
                b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/evil\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });
        let cfg_redir = dl_cfg(&srv_redir.url, &id);
        let e_redir = stage_release(home.path(), &cfg_redir, &u409)
            .await
            .unwrap_err();
        assert_eq!(
            e_redir.failure.code,
            NodeUpgradeFailureCode::RedirectRefused
        );
        assert_eq!(srv_redir.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn rate_limit_429_retries_with_backoff_and_succeeds() {
        let home = tempfile::tempdir().unwrap();
        let bytes = archive("1.2.9", &info("1.2.9"), None);
        let u = request("nup_429", "1.2.9", &bytes);
        let sha = u.sha256.clone();
        let payload = bytes.clone();
        let (id, _) = test_identity();
        let get_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let srv = start_http_server(move |_idx, req, stream| {
            if req.path == "/node/upgrades/nup_429" {
                let cur_get = get_idx.fetch_add(1, Ordering::Relaxed);
                if cur_get < 2 {
                    let _ = stream.write_all(
                        b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else {
                    write_archive_response(stream, req, &payload, &sha, None);
                }
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let mut cfg = dl_cfg(&srv.url, &id);
        cfg.timing.backoff_initial = Duration::from_millis(5);
        cfg.timing.backoff_max = Duration::from_millis(20);
        let dir = stage_release(home.path(), &cfg, &u).await.unwrap();
        assert!(dir.join("bin/steve-node").is_file());
        assert!(srv.requests.lock().unwrap().len() >= 3);
    }

    #[tokio::test]
    async fn progress_409_aborts_staging_without_losing_partial() {
        let home = tempfile::tempdir().unwrap();
        let bytes = archive("1.2.10", &info("1.2.10"), None);
        let u = request("nup_p409", "1.2.10", &bytes);
        let sha = u.sha256.clone();
        let cut = bytes.len() / 2;
        let payload = bytes.clone();
        let (id, _) = test_identity();
        let prog_409_sent = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let prog_409_get = Arc::clone(&prog_409_sent);
        let get_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let srv_shutdown = Arc::new(Mutex::new(None::<Arc<(Mutex<bool>, std::sync::Condvar)>>));
        let srv_shutdown_ref = Arc::clone(&srv_shutdown);
        let srv = start_http_server(move |_idx, req, stream| {
            if req.path == "/node/upgrades/nup_p409" {
                let cur_get = get_idx.fetch_add(1, Ordering::Relaxed);
                if cur_get == 0 {
                    write_archive_response(stream, req, &payload, &sha, Some(cut));
                } else {
                    if let Some(sd) = srv_shutdown_ref.lock().unwrap().as_ref() {
                        let _ = wait_until_ready_or_shutdown(
                            &prog_409_get,
                            sd,
                            Duration::from_secs(10),
                        );
                    }
                    let _ = stream.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            } else if req.path == "/node/upgrades/nup_p409/progress" {
                let _guard = CondvarNotifyGuard(Arc::clone(&prog_409_sent));
                let _ = stream.write_all(
                    b"HTTP/1.1 409 Conflict\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let _ = stream.flush();
            }
        });
        *srv_shutdown.lock().unwrap() = Some(Arc::clone(&srv.shutdown));
        let mut cfg = dl_cfg(&srv.url, &id);
        cfg.timing.progress_interval = Duration::ZERO;
        let err = stage_release(home.path(), &cfg, &u).await.unwrap_err();
        assert_eq!(err.failure.code, NodeUpgradeFailureCode::StageConflict);
        assert!(partial_path(&home.path().join("releases"), &u.sha256).is_file());
    }

    #[tokio::test]
    async fn tailcat_pairing_routes_resumable_upgrade_download_through_tunnel() {
        let home = tempfile::tempdir().unwrap();
        let bytes = archive("1.2.11", &info("1.2.11"), None);
        let u = request("nup_tc", "1.2.11", &bytes);
        let sha = u.sha256.clone();
        let cut = bytes.len() / 2;
        let payload = bytes.clone();
        let (id, _) = test_identity();
        let get_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let srv = start_http_server(move |_idx, req, stream| {
            if req.path == "/node/upgrades/nup_tc" {
                let cur_get = get_idx.fetch_add(1, Ordering::Relaxed);
                write_archive_response(stream, req, &payload, &sha, (cur_get == 0).then_some(cut));
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let listen_addr = srv.url.trim_start_matches("http://");
        let args_log = home.path().join("tailcat-args.txt");
        let script = home.path().join("fake-tailcat");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" > \"{}\"\nprintf '# forwarding {listen_addr} -> remote tcFake:8442\\n' >&2\nsleep 30\n",
                args_log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = dl_cfg(
            "tailcat:tcpGFwWCB4nRddSA5iOpp6k0zTflr20JYFvzjEHFNyeJ:8442",
            &id,
        );
        cfg.plain_ok = false;
        cfg.timing.backoff_initial = Duration::from_millis(10);
        cfg.tailcat_program = Some(script);
        let dir = stage_release(home.path(), &cfg, &u).await.unwrap();
        assert!(dir.join("bin/steve-node").is_file());
        let recorded_args = std::fs::read_to_string(&args_log).unwrap();
        assert_eq!(
            recorded_args.trim(),
            "forward tcpGFwWCB4nRddSA5iOpp6k0zTflr20JYFvzjEHFNyeJ 0:8442"
        );
    }

    #[test]
    fn run_switch_emits_typed_rolled_back_and_rollback_failed_health_codes() {
        let home = tempfile::tempdir().unwrap();
        switching(home.path(), "nup_start_err");
        struct FailStart(PathBuf);
        impl ServiceOps for FailStart {
            fn stop(&mut self) -> anyhow::Result<()> {
                Ok(())
            }
            fn update(&mut self, _: &Path) -> anyhow::Result<()> {
                Ok(())
            }
            fn start(&mut self) -> anyhow::Result<()> {
                // Fail candidate start once, succeed on rollback start.
                if self.0.join("failed_once").exists() {
                    Ok(())
                } else {
                    std::fs::write(self.0.join("failed_once"), b"1")?;
                    anyhow::bail!("candidate crashed");
                }
            }
        }
        let mut svc_err = FailStart(home.path().to_path_buf());
        let s_err = run_switch(
            home.path(),
            "nup_start_err",
            &mut svc_err,
            Duration::from_millis(5),
        )
        .unwrap();
        assert_eq!(s_err.phase, "rolled_back");
        let f_err = s_err.failure.expect("structured RolledBack failure");
        assert_eq!(f_err.step, NodeUpgradeStep::Switching);
        assert_eq!(f_err.code, NodeUpgradeFailureCode::RolledBack);
        assert!(f_err.switched);

        switching(home.path(), "nup_health_err");
        let mut svc_health = Fake {
            home: home.path().into(),
            op: "nup_health_err".into(),
            calls: vec![],
            links: false,
            supervised: false,
            current: home.path().join("releases/old"),
        };
        let s_health = run_switch(
            home.path(),
            "nup_health_err",
            &mut svc_health,
            Duration::from_millis(5),
        )
        .unwrap();
        assert_eq!(s_health.phase, "rolled_back");
        let f_health = s_health
            .failure
            .expect("structured RollbackFailedHealth failure");
        assert_eq!(f_health.step, NodeUpgradeStep::Switching);
        assert_eq!(f_health.code, NodeUpgradeFailureCode::RollbackFailedHealth);
        assert!(f_health.switched);
        assert_eq!(f_health.duration_ms, Some(1000));
    }

    #[tokio::test]
    async fn read_timeout_stall_recovers_via_range_resume() {
        let home = tempfile::tempdir().unwrap();
        let bytes = archive("1.2.3", &info("1.2.3"), None);
        let u = request("nup_read_to", "1.2.3", &bytes);
        let sha = u.sha256.clone();
        let (id, _) = test_identity();
        let payload = bytes.clone();
        let cut = payload.len() / 2;
        assert!(cut > 0);
        let ranges = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let ranges_seen = Arc::clone(&ranges);
        let get_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let release_first = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let release_first_srv = Arc::clone(&release_first);
        let srv_shutdown = Arc::new(Mutex::new(None::<Arc<(Mutex<bool>, std::sync::Condvar)>>));
        let srv_shutdown_ref = Arc::clone(&srv_shutdown);
        let srv = start_http_server(move |_idx, req, stream| {
            if req.method == "POST" {
                let _ = stream.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let _ = stream.flush();
                return;
            }
            assert_eq!(req.method, "GET");
            assert_eq!(req.path, "/node/upgrades/nup_read_to");
            ranges_seen
                .lock()
                .unwrap()
                .push(req.headers.get("range").cloned());
            let cur_get = get_idx.fetch_add(1, Ordering::Relaxed);
            if cur_get == 0 {
                write_archive_response(stream, req, &payload, &sha, Some(cut));
                if let Some(sd) = srv_shutdown_ref.lock().unwrap().as_ref() {
                    let _ = wait_until_ready_or_shutdown(
                        &release_first_srv,
                        sd,
                        Duration::from_secs(15),
                    );
                }
            } else {
                let _guard = CondvarNotifyGuard(Arc::clone(&release_first_srv));
                write_archive_response(stream, req, &payload, &sha, None);
            }
        });
        *srv_shutdown.lock().unwrap() = Some(Arc::clone(&srv.shutdown));
        let mut cfg = dl_cfg(&srv.url, &id);
        cfg.timing = DownloadTiming {
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(2),
            stall_patience: Duration::from_secs(15),
            backoff_initial: Duration::from_millis(20),
            backoff_max: Duration::from_millis(60),
            progress_interval: Duration::from_secs(3600),
        };
        let dir = stage_release(home.path(), &cfg, &u).await.unwrap();
        assert_eq!(dir, home.path().join("releases/1.2.3"));
        assert!(dir.join("bin/steve-node").is_file());
        let recorded = ranges.lock().unwrap().clone();
        assert!(
            recorded.len() >= 2,
            "expected read-timeout reconnect: {recorded:?}"
        );
        assert_eq!(recorded[0], None);
        let expected_range = format!("bytes={cut}-");
        assert!(
            recorded[1..]
                .iter()
                .all(|r| r.as_deref() == Some(expected_range.as_str())),
            "every resume GET after read timeout must request {expected_range}: {recorded:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stall_tracker_pauses_backoff_and_ignores_non_advancing_offsets() {
        let timing = DownloadTiming {
            connect_timeout: Duration::from_secs(30),
            read_timeout: Duration::from_secs(60),
            stall_patience: identity::UPGRADE_STAGE_STALL,
            backoff_initial: BACKOFF_INITIAL,
            backoff_max: BACKOFF_MAX,
            progress_interval: identity::UPGRADE_PROGRESS_REPORT_INTERVAL,
        };
        let mut tracker = StallTracker::new(100, &timing);
        tokio::time::advance(Duration::from_secs(100)).await;
        assert_eq!(tracker.remaining(), Duration::from_secs(500));

        // Re-downloading up to `highest_offset` after a 200 reset must not refresh the deadline.
        tracker.observe_offset(100);
        assert_eq!(tracker.remaining(), Duration::from_secs(500));

        // Strictly passing `highest_offset` refreshes the stall deadline and resets backoff.
        tracker.observe_offset(101);
        assert_eq!(tracker.remaining(), Duration::from_secs(600));

        // Transient failures or reconnects with zero new bytes must not refresh the stall clock.
        tokio::time::advance(Duration::from_secs(100)).await;
        let mut sleeps = Vec::new();
        sleeps.push(tracker.record_transient(NodeUpgradeTransientError::ServerError, None));
        assert_eq!(tracker.remaining(), Duration::from_secs(500));
        for _ in 0..6 {
            sleeps.push(tracker.record_transient(NodeUpgradeTransientError::ServerError, None));
        }
        assert_eq!(
            sleeps,
            vec![2, 4, 8, 16, 32, 60, 60]
                .into_iter()
                .map(Duration::from_secs)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            tracker.record_transient(
                NodeUpgradeTransientError::RateLimited,
                Some(Duration::from_secs(90))
            ),
            Duration::from_secs(60)
        );
        tokio::time::advance(identity::UPGRADE_STAGE_STALL - Duration::from_secs(100)).await;
        assert!(tracker.remaining().is_zero());
        let err = tracker.stall_error(101, 1000, None);
        assert_eq!(err.failure.code, NodeUpgradeFailureCode::DownloadStall);
        assert_eq!(err.failure.duration_ms, Some(600_000));
        assert_eq!(
            err.failure.transient_error,
            Some(NodeUpgradeTransientError::RateLimited)
        );
    }

    #[tokio::test]
    async fn repeated_200_reset_without_advancing_highest_offset_stalls() {
        let home = tempfile::tempdir().unwrap();
        let bytes = archive("1.2.12", &info("1.2.12"), None);
        let cut = bytes.len() / 2;
        let u = request("nup_200_stall", "1.2.12", &bytes);
        let sha = u.sha256.clone();
        let payload = bytes.clone();
        let (id, _) = test_identity();
        let ready = Arc::new(tokio::sync::Notify::new());
        let ready_srv = Arc::clone(&ready);
        let dummy_wait = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let srv_shutdown = Arc::new(Mutex::new(None::<Arc<(Mutex<bool>, std::sync::Condvar)>>));
        let srv_shutdown_ref = Arc::clone(&srv_shutdown);
        let srv = start_http_server(move |idx, _req, stream| {
            if idx < 2 {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nETag: \"{sha}\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&payload[..cut]);
                let _ = stream.flush();
            } else {
                ready_srv.notify_one();
                if let Some(sd) = srv_shutdown_ref.lock().unwrap().as_ref() {
                    let _ = wait_until_ready_or_shutdown(&dummy_wait, sd, Duration::from_secs(15));
                }
            }
        });
        *srv_shutdown.lock().unwrap() = Some(Arc::clone(&srv.shutdown));
        let mut cfg = dl_cfg(&srv.url, &id);
        cfg.timing.read_timeout = Duration::from_secs(700);
        cfg.timing.stall_patience = identity::UPGRADE_STAGE_STALL;
        cfg.timing.backoff_initial = Duration::from_millis(5);
        cfg.timing.backoff_max = Duration::from_secs(60);
        let home_dir = home.path().to_path_buf();
        let u_task = u.clone();
        let mut handle = tokio::spawn(async move { stage_release(&home_dir, &cfg, &u_task).await });
        wait_ready_or_task_exit(&ready, &mut handle).await;
        tokio::time::pause();
        tokio::time::advance(identity::UPGRADE_STAGE_STALL + Duration::from_secs(1)).await;
        let err = handle.await.unwrap().unwrap_err();
        tokio::time::resume();

        assert_eq!(err.failure.code, NodeUpgradeFailureCode::DownloadStall);
        assert_eq!(err.failure.offset, Some(cut as u64));
        assert_eq!(
            err.failure.transient_error,
            Some(NodeUpgradeTransientError::StreamInterrupted)
        );
        assert!(err.failure.duration_ms.is_some_and(|ms| ms >= 600_000));
    }

    #[tokio::test(start_paused = true)]
    async fn tailcat_missing_reports_tunnel_failed_on_stall() {
        let home = tempfile::tempdir().unwrap();
        let bytes = archive("1.2.13", &info("1.2.13"), None);
        let u = request("nup_missing_tc", "1.2.13", &bytes);
        let (id, _) = test_identity();
        let mut cfg = dl_cfg(
            "tailcat:tcpGFwWCB4nRddSA5iOpp6k0zTflr20JYFvzjEHFNyeJ:8442",
            &id,
        );
        cfg.plain_ok = false;
        cfg.timing.stall_patience = identity::UPGRADE_STAGE_STALL;
        cfg.timing.backoff_initial = Duration::from_secs(2);
        cfg.timing.backoff_max = Duration::from_secs(60);
        cfg.tailcat_program = Some(home.path().join("no-such-tailcat"));
        let err = stage_release(home.path(), &cfg, &u).await.unwrap_err();
        assert_eq!(err.failure.code, NodeUpgradeFailureCode::DownloadStall);
        assert_eq!(
            err.failure.transient_error,
            Some(NodeUpgradeTransientError::TunnelFailed)
        );
        assert!(err.failure.duration_ms.is_some_and(|ms| ms >= 600_000));
    }

    #[tokio::test]
    async fn progress_report_does_not_block_download_stream() {
        // Hold POST#0 shorter than PROGRESS_HTTP_TIMEOUT so the delayed handler only catches
        // blocking clients without letting reqwest's progress timeout fire first.
        const FIRST_PROGRESS_HOLD_TIMEOUT: Duration = Duration::from_secs(6);
        const _: () = assert!(
            FIRST_PROGRESS_HOLD_TIMEOUT.as_millis()
                < crate::dial::PROGRESS_HTTP_TIMEOUT.as_millis()
        );
        let home = tempfile::tempdir().unwrap();
        let bytes = archive("1.2.14", &info("1.2.14"), None);
        let u = request("nup_nonblock", "1.2.14", &bytes);
        let sha = u.sha256.clone();
        let payload = bytes.clone();
        let cut = payload.len() / 2;
        assert!(cut > 0);
        let (id, _) = test_identity();
        let prog_started = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let prog_finished = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let prog_started_srv = Arc::clone(&prog_started);
        let prog_finished_srv = Arc::clone(&prog_finished);
        let prog_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let prog_calls_srv = Arc::clone(&prog_calls);
        let first_prog_woken_by_final = Arc::new(AtomicBool::new(false));
        let first_prog_woken_srv = Arc::clone(&first_prog_woken_by_final);
        let srv_shutdown = Arc::new(Mutex::new(None::<Arc<(Mutex<bool>, std::sync::Condvar)>>));
        let srv_shutdown_ref = Arc::clone(&srv_shutdown);
        let srv = start_http_server(move |_idx, req, stream| {
            if req.path == "/node/upgrades/nup_nonblock" {
                let etag = format!("\"{sha}\"");
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/gzip\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&payload[..cut]);
                let _ = stream.flush();
                // Wait for the background /progress request to be in-flight and stalled before
                // writing the rest of the body on this same GET socket.
                if let Some(sd) = srv_shutdown_ref.lock().unwrap().as_ref() {
                    let _ = wait_until_ready_or_shutdown(
                        &prog_started_srv,
                        sd,
                        Duration::from_secs(10),
                    );
                }
                let _ = stream.write_all(&payload[cut..]);
                let _ = stream.flush();
            } else if req.path == "/node/upgrades/nup_nonblock/progress" {
                let call = prog_calls_srv.fetch_add(1, Ordering::Relaxed);
                if call == 0 {
                    *prog_started_srv.0.lock().unwrap() = true;
                    prog_started_srv.1.notify_all();
                    let woken = srv_shutdown_ref.lock().unwrap().as_ref().is_some_and(|sd| {
                        wait_until_ready_or_shutdown(
                            &prog_finished_srv,
                            sd,
                            FIRST_PROGRESS_HOLD_TIMEOUT,
                        )
                    });
                    first_prog_woken_srv.store(woken, Ordering::Release);
                } else {
                    *prog_finished_srv.0.lock().unwrap() = true;
                    prog_finished_srv.1.notify_all();
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        *srv_shutdown.lock().unwrap() = Some(Arc::clone(&srv.shutdown));
        let mut cfg = dl_cfg(&srv.url, &id);
        cfg.timing.progress_interval = Duration::ZERO;
        let dir = stage_release(home.path(), &cfg, &u).await.unwrap();
        drop(srv);
        assert!(dir.join("bin/steve-node").is_file());
        assert!(prog_calls.load(Ordering::Relaxed) >= 2);
        assert!(*prog_started.0.lock().unwrap());
        assert!(
            first_prog_woken_by_final.load(Ordering::Acquire),
            "initial /progress POST timed out instead of being woken by the final /progress POST"
        );
    }

    #[tokio::test]
    async fn stage_prunes_stale_partials_and_unlinks_symlink_without_removing_directory() {
        let home = tempfile::tempdir().unwrap();
        let bytes = archive("1.2.15", &info("1.2.15"), None);
        let u = request("nup_prune", "1.2.15", &bytes);
        let sha = u.sha256.clone();
        let payload = bytes.clone();
        let (id, _) = test_identity();
        let releases = home.path().join("releases");
        std::fs::create_dir_all(&releases).unwrap();

        let stale_other = releases.join(format!(".partial-{}", "b".repeat(64)));
        std::fs::write(&stale_other, b"stale").unwrap();
        let keep_dir = releases.join("1.0.0");
        std::fs::create_dir(&keep_dir).unwrap();

        let partial = partial_path(&releases, &u.sha256);
        let decoy = home.path().join("decoy.txt");
        std::fs::write(&decoy, b"untouched").unwrap();
        std::os::unix::fs::symlink(&decoy, &partial).unwrap();

        let srv = start_http_server(move |_idx, req, stream| {
            write_archive_response(stream, req, &payload, &sha, None);
        });
        let cfg = dl_cfg(&srv.url, &id);
        let dir = stage_release(home.path(), &cfg, &u).await.unwrap();
        assert!(dir.join("bin/steve-node").is_file());
        assert!(!stale_other.exists(), "stale partial must be cleaned up");
        assert!(keep_dir.is_dir(), "existing release dir must remain");
        assert_eq!(std::fs::read(&decoy).unwrap(), b"untouched");

        // Directory at `.partial-<sha>` returns typed LocalStorage and is not removed.
        let u2 = request("nup_dir_err", "1.2.15", &bytes);
        std::fs::create_dir(&partial).unwrap();
        let err = stage_release(home.path(), &cfg, &u2).await.unwrap_err();
        assert_eq!(err.failure.code, NodeUpgradeFailureCode::LocalStorage);
        assert!(partial.is_dir(), "directory at partial path stays intact");
    }

    struct RecordedOutcomeHandle(Option<String>, Arc<Mutex<Vec<String>>>);

    impl metrics::HistogramFn for RecordedOutcomeHandle {
        fn record(&self, _value: f64) {
            if let Some(outcome) = &self.0 {
                self.1.lock().unwrap().push(outcome.clone());
            }
        }
    }

    struct HistogramRecorder {
        outcomes: Arc<Mutex<Vec<String>>>,
    }

    impl HistogramRecorder {
        fn new() -> Self {
            Self {
                outcomes: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn take(&self) -> Vec<String> {
            self.outcomes.lock().unwrap().drain(..).collect()
        }
    }

    impl metrics::Recorder for HistogramRecorder {
        fn describe_counter(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_gauge(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_histogram(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn register_counter(
            &self,
            _: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Counter {
            metrics::Counter::noop()
        }
        fn register_gauge(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
            metrics::Gauge::noop()
        }
        fn register_histogram(
            &self,
            key: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Histogram {
            if key.name() == "steve_node_upgrade_http_duration_seconds" {
                let outcome = key
                    .labels()
                    .find(|l| l.key() == "outcome")
                    .map(|l| l.value().to_string());
                metrics::Histogram::from_arc(Arc::new(RecordedOutcomeHandle(
                    outcome,
                    Arc::clone(&self.outcomes),
                )))
            } else {
                metrics::Histogram::noop()
            }
        }
    }

    struct WithRecorder<F>(std::pin::Pin<Box<F>>, Arc<HistogramRecorder>);

    impl<F: std::future::Future> std::future::Future for WithRecorder<F> {
        type Output = F::Output;
        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Self::Output> {
            let rec = Arc::clone(&self.1);
            metrics::with_local_recorder(rec.as_ref(), || self.0.as_mut().poll(cx))
        }
    }

    async fn run_stage_with_recorder(
        rec: &Arc<HistogramRecorder>,
        home: &Path,
        cfg: &UpgradeDownloadConfig,
        u: &NodeUpgrade,
    ) -> Result<PathBuf, StageError> {
        WithRecorder(Box::pin(stage_release(home, cfg, u)), Arc::clone(rec)).await
    }

    #[tokio::test]
    async fn stage_release_records_histogram_exactly_once_per_outcome() {
        let home = tempfile::tempdir().unwrap();
        let bytes = archive("1.2.16", &info("1.2.16"), None);
        let (id, _) = test_identity();
        let rec = Arc::new(HistogramRecorder::new());
        let releases = home.path().join("releases");
        std::fs::create_dir_all(&releases).unwrap();

        // 1. redirect_refused
        let u_redir = request("nup_m_redir", "1.2.16", &bytes);
        let srv_redir = start_http_server(move |_idx, _req, stream| {
            let _ = stream.write_all(
                b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });
        assert!(
            run_stage_with_recorder(&rec, home.path(), &dl_cfg(&srv_redir.url, &id), &u_redir)
                .await
                .is_err()
        );
        assert_eq!(rec.take(), vec!["redirect_refused"]);

        // 2. download_failed (ETag mismatch)
        let srv_etag = start_http_server(move |_idx, _req, stream| {
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nETag: \"deadbeef\"\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789",
            );
        });
        assert!(
            run_stage_with_recorder(&rec, home.path(), &dl_cfg(&srv_etag.url, &id), &u_redir)
                .await
                .is_err()
        );
        assert_eq!(rec.take(), vec!["download_failed"]);

        // 3. size_mismatch (416)
        let partial = partial_path(&releases, &u_redir.sha256);
        std::fs::write(&partial, &bytes[..10]).unwrap();
        let srv_416 = start_http_server(move |_idx, _req, stream| {
            let _ = stream.write_all(
                b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */5\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });
        assert!(
            run_stage_with_recorder(&rec, home.path(), &dl_cfg(&srv_416.url, &id), &u_redir)
                .await
                .is_err()
        );
        assert_eq!(rec.take(), vec!["size_mismatch"]);

        // 4. unpack_failed (valid archive hash, invalid release binary)
        let bad_bin = archive("1.2.16", &info("9.9.9"), None);
        let u_unpack = request("nup_m_unpack", "1.2.16", &bad_bin);
        let sha_u = u_unpack.sha256.clone();
        let payload_u = bad_bin.clone();
        let srv_unpack = start_http_server(move |_idx, req, stream| {
            write_archive_response(stream, req, &payload_u, &sha_u, None);
        });
        assert!(
            run_stage_with_recorder(&rec, home.path(), &dl_cfg(&srv_unpack.url, &id), &u_unpack)
                .await
                .is_err()
        );
        assert_eq!(rec.take(), vec!["unpack_failed"]);

        // 5. cached_partial
        std::fs::write(&partial, &bytes).unwrap();
        let _ = run_stage_with_recorder(&rec, home.path(), &dl_cfg(&srv_416.url, &id), &u_redir)
            .await
            .unwrap();
        assert_eq!(rec.take(), vec!["cached_partial"]);

        // 6. stage_conflict (409)
        let srv_409 = start_http_server(move |_idx, _req, stream| {
            let _ = stream.write_all(
                b"HTTP/1.1 409 Conflict\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });
        assert!(
            run_stage_with_recorder(&rec, home.path(), &dl_cfg(&srv_409.url, &id), &u_redir)
                .await
                .is_err()
        );
        assert_eq!(rec.take(), vec!["stage_conflict"]);

        // 7. clock_skew (403 UpgradeHttpRefusal::ClockSkew)
        let srv_skew = start_http_server(move |_idx, _req, stream| {
            let body = serde_json::to_string(&identity::UpgradeHttpRefusal::ClockSkew {
                hub_ms: 1_700_000_000_000,
            })
            .unwrap();
            let resp = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });
        assert!(
            run_stage_with_recorder(&rec, home.path(), &dl_cfg(&srv_skew.url, &id), &u_redir)
                .await
                .is_err()
        );
        assert_eq!(rec.take(), vec!["clock_skew"]);

        // 8. auth_refused (403 empty)
        let srv_403 = start_http_server(move |_idx, _req, stream| {
            let _ = stream.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });
        assert!(
            run_stage_with_recorder(&rec, home.path(), &dl_cfg(&srv_403.url, &id), &u_redir)
                .await
                .is_err()
        );
        assert_eq!(rec.take(), vec!["auth_refused"]);

        // 9. local_storage (directory at `.partial-<sha>`)
        let dir_conflict_bytes = archive("1.2.17", &info("1.2.17"), None);
        let u_local = request("nup_m_local", "1.2.17", &dir_conflict_bytes);
        let local_partial = partial_path(&releases, &u_local.sha256);
        std::fs::create_dir(&local_partial).unwrap();
        assert!(
            run_stage_with_recorder(&rec, home.path(), &dl_cfg(&srv_403.url, &id), &u_local)
                .await
                .is_err()
        );
        assert_eq!(rec.take(), vec!["local_storage"]);

        // 10. ok
        let u_ok = request("nup_m_ok", "1.2.16", &bytes);
        let sha_ok = u_ok.sha256.clone();
        let payload_ok = bytes.clone();
        let srv_ok = start_http_server(move |_idx, req, stream| {
            write_archive_response(stream, req, &payload_ok, &sha_ok, None);
        });
        let _ = run_stage_with_recorder(&rec, home.path(), &dl_cfg(&srv_ok.url, &id), &u_ok)
            .await
            .unwrap();
        assert_eq!(rec.take(), vec!["ok"]);
    }

    #[tokio::test]
    async fn classify_reqwest_error_distinguishes_tls_from_connect_with_tls_hostname() {
        let tls_cfg =
            steve_node_wire::tls::client_config(&steve_node_wire::tls::Trust::Pin([0x11; 32]))
                .unwrap()
                .unwrap();

        let plaintext_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let plaintext_addr = plaintext_listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            let (mut stream, _) = plaintext_listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 64];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            let _ = stream.flush();
        });
        let tls_client = reqwest::Client::builder()
            .no_proxy()
            .use_preconfigured_tls((*tls_cfg).clone())
            .connect_timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let tls_err = tls_client
            .get(format!("https://{plaintext_addr}/node/upgrades/op"))
            .send()
            .await
            .unwrap_err();
        let _ = srv.join();
        assert!(
            steve_node_wire::tls::is_tls_failure(&tls_err),
            "expected typed rustls failure in chain: {tls_err:?}"
        );
        assert_eq!(
            classify_reqwest_error(&tls_err),
            NodeUpgradeTransientError::TlsError
        );

        let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);

        let plain_client = reqwest::Client::builder()
            .no_proxy()
            .resolve("hub-tls.example.invalid", closed_addr)
            .connect_timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let plain_connect_err = plain_client
            .get(format!(
                "http://hub-tls.example.invalid:{}/node/upgrades/op",
                closed_addr.port()
            ))
            .send()
            .await
            .unwrap_err();
        assert_eq!(
            plain_connect_err.url().and_then(|u| u.host_str()),
            Some("hub-tls.example.invalid")
        );
        assert_eq!(
            classify_reqwest_error(&plain_connect_err),
            NodeUpgradeTransientError::ConnectFailed
        );

        let https_closed_client = reqwest::Client::builder()
            .no_proxy()
            .use_preconfigured_tls((*tls_cfg).clone())
            .resolve("hub-tls.example.invalid", closed_addr)
            .connect_timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let https_connect_err = https_closed_client
            .get(format!(
                "https://hub-tls.example.invalid:{}/node/upgrades/op",
                closed_addr.port()
            ))
            .send()
            .await
            .unwrap_err();
        assert_eq!(
            https_connect_err.url().and_then(|u| u.host_str()),
            Some("hub-tls.example.invalid")
        );
        assert_eq!(
            classify_reqwest_error(&https_connect_err),
            NodeUpgradeTransientError::ConnectFailed
        );
    }

    #[tokio::test]
    async fn cancelling_staging_aborts_download_keeps_partial_and_resumes_on_retry() {
        let home = tempfile::tempdir().unwrap();
        let bytes = archive("1.2.18", &info("1.2.18"), None);
        let cut = bytes.len() / 3;
        assert!(cut > 0);
        let (id, _) = test_identity();

        let u1 = request("nup_cancel_1", "1.2.18", &bytes);
        let sha = u1.sha256.clone();
        let payload = bytes.clone();
        let first_cut_sent = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let first_cut_srv = Arc::clone(&first_cut_sent);
        let srv1 = start_http_server(move |_idx, req, stream| {
            if req.method == "POST" {
                let _ = stream.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                return;
            }
            assert_eq!(req.method, "GET");
            let hdrs = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"{sha}\"\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = stream.write_all(hdrs.as_bytes());
            let _ = stream.write_all(&payload[..cut]);
            let _ = stream.flush();
            let (flag, cv) = &*first_cut_srv;
            *flag.lock().unwrap() = true;
            cv.notify_all();
            let _ = stream.shutdown(std::net::Shutdown::Both);
        });

        let upgrader = ServiceUpgrader {
            home: home.path().into(),
            build: build("1.0.0"),
            release: home.path().join("releases/current"),
            lock: Arc::new(tokio::sync::Mutex::new(())),
            staging_cancels: Arc::new(Mutex::new(HashMap::new())),
        };
        let mut cfg = dl_cfg(&srv1.url, &id);
        cfg.timing.backoff_initial = Duration::from_secs(30);
        cfg.timing.backoff_max = Duration::from_secs(30);
        cfg.timing.stall_patience = Duration::from_secs(60);

        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        upgrader
            .staging_cancels
            .lock()
            .unwrap()
            .insert("nup_cancel_1".into(), cancel_tx);
        let rec1 = Record {
            state: NodeUpgradeState {
                operation: u1.operation.clone(),
                phase: "staging".into(),
                version: u1.build.version.clone(),
                previous: Some("1.0.0".into()),
                error: None,
                failure: None,
                updated: Timestamp(now()),
            },
            request: u1.clone(),
            release: None,
            previous_release: None,
        };
        save(home.path(), &rec1).unwrap();

        let home_bg = home.path().to_path_buf();
        let req_bg = u1.clone();
        let cfg_bg = cfg.clone();
        let cancels_bg = Arc::clone(&upgrader.staging_cancels);
        let lock_bg = Arc::clone(&upgrader.lock);
        let task = tokio::spawn(async move {
            let outcome = stage_release_with_cancel(&home_bg, &cfg_bg, &req_bg, cancel_rx).await;
            let _g = lock_bg.lock().await;
            cancels_bg.lock().unwrap().remove("nup_cancel_1");
            let mut latest = load(&home_bg, "nup_cancel_1").unwrap().unwrap();
            if latest.state.phase != "abandoned" && matches!(outcome, Ok(StageOutcome::Abandoned)) {
                set_phase(&home_bg, &mut latest, "abandoned", None, None);
            }
            outcome
        });

        let partial = partial_path(&home.path().join("releases"), &u1.sha256);
        let wait_started = Instant::now();
        while std::fs::metadata(&partial).map_or(0, |m| m.len()) < cut as u64 {
            assert!(wait_started.elapsed() < Duration::from_secs(5));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        {
            let (flag, cv) = &*first_cut_sent;
            let mut g = flag.lock().unwrap();
            while !*g {
                g = cv.wait(g).unwrap();
            }
        }

        let node = LocalNode::open(steve_node::NodeConfig {
            node: NodeId::new("fixture").unwrap(),
            home: home.path().join("journal"),
            roots: vec![],
            capacity: Capacity {
                sessions: 0,
                jobs: 0,
                execs: 0,
            },
            storage: Default::default(),
            ceiling: Default::default(),
            acp: steve_acp::AcpConfig {
                adapters: Default::default(),
                declared: Default::default(),
                node: "/usr/bin/false".into(),
                claude_executable: "/usr/bin/false".into(),
                claude_config_dir: None,
                steve_home: home.path().join("steve"),
                codex_home: home.path().join("codex"),
                user_home: home.path().into(),
                version: "test".into(),
            },
        })
        .unwrap();

        let switch_started = Instant::now();
        let switched = upgrader
            .switch(
                &node,
                UpgradeSwitch {
                    operation: OperationId::new("nup_cancel_1").unwrap(),
                    abandon: true,
                    force: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(switched.phase, "abandoned");
        let task_res = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("cancel must abort backoff promptly")
            .unwrap()
            .unwrap();
        assert!(matches!(task_res, StageOutcome::Abandoned));
        assert!(switch_started.elapsed() < Duration::from_secs(5));
        assert_eq!(
            load(home.path(), "nup_cancel_1")
                .unwrap()
                .unwrap()
                .state
                .phase,
            "abandoned"
        );
        assert_eq!(std::fs::metadata(&partial).unwrap().len(), cut as u64);

        // Retry with a new operation resumes via Range: bytes=<cut>- from the kept partial file.
        let u2 = request("nup_cancel_retry", "1.2.18", &bytes);
        let sha2 = u2.sha256.clone();
        let payload2 = bytes.clone();
        let saw_ranges = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let saw_ranges_srv = Arc::clone(&saw_ranges);
        let srv2 = start_http_server(move |_idx, req, stream| {
            if req.method == "POST" {
                let _ = stream.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                return;
            }
            if req.method == "GET" {
                saw_ranges_srv
                    .lock()
                    .unwrap()
                    .push(req.headers.get("range").cloned());
            }
            write_archive_response(stream, req, &payload2, &sha2, None);
        });
        let dir2 = stage_release(home.path(), &dl_cfg(&srv2.url, &id), &u2)
            .await
            .unwrap();
        assert_eq!(dir2, home.path().join("releases/1.2.18"));
        assert_eq!(
            saw_ranges.lock().unwrap().as_slice(),
            &[Some(format!("bytes={cut}-"))]
        );
    }

    #[tokio::test]
    async fn stage_supersedes_unfinished_staged_record_and_rejects_switching() {
        // SAFETY: plain loopback fixture server; enabled before `stage()` checks `loopback_plaintext_allowed()`.
        unsafe { std::env::set_var("STEVE_NODE_LOOPBACK_PLAINTEXT", "1") };
        let home = tempfile::tempdir().unwrap();
        let (id, _) = test_identity();
        let bytes = archive("1.2.19", &info("1.2.19"), None);
        let u_new = request("nup_new_1219", "1.2.19", &bytes);
        let sha_new = u_new.sha256.clone();
        let payload_new = bytes.clone();
        let srv = start_http_server(move |_idx, req, stream| {
            if req.method == "POST" {
                let _ = stream.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                return;
            }
            write_archive_response(stream, req, &payload_new, &sha_new, None);
        });
        let cfg_home = Home(home.path().to_path_buf());
        cfg_home
            .save_pairing(&crate::config::Pairing {
                hub_url: srv.url.clone(),
                hub_id: "hub-test".into(),
                node_id: "n_test".into(),
                pin: None,
                loopback: true,
                hub_key: None,
                name: "node".into(),
            })
            .unwrap();
        id.save(&cfg_home.identity()).unwrap();

        let old_dir = home.path().join("releases/1.1.0");
        std::fs::create_dir_all(old_dir.join("bin")).unwrap();
        std::fs::write(old_dir.join("bin/steve-node"), b"old").unwrap();
        let u_old = request("nup_old_staged", "1.1.0", b"old-archive");
        save(
            home.path(),
            &Record {
                state: NodeUpgradeState {
                    operation: u_old.operation.clone(),
                    phase: "staged".into(),
                    version: "1.1.0".into(),
                    previous: Some("1.0.0".into()),
                    error: None,
                    failure: None,
                    updated: Timestamp(1),
                },
                request: u_old,
                release: Some(old_dir.clone()),
                previous_release: None,
            },
        )
        .unwrap();

        let upgrader = ServiceUpgrader {
            home: home.path().into(),
            build: build("1.0.0"),
            release: home.path().join("releases/current"),
            lock: Arc::new(tokio::sync::Mutex::new(())),
            staging_cancels: Arc::new(Mutex::new(HashMap::new())),
        };
        let node = LocalNode::open(steve_node::NodeConfig {
            node: NodeId::new("fixture").unwrap(),
            home: home.path().join("journal"),
            roots: vec![],
            capacity: Capacity {
                sessions: 0,
                jobs: 0,
                execs: 0,
            },
            storage: Default::default(),
            ceiling: Default::default(),
            acp: steve_acp::AcpConfig {
                adapters: Default::default(),
                declared: Default::default(),
                node: "/usr/bin/false".into(),
                claude_executable: "/usr/bin/false".into(),
                claude_config_dir: None,
                steve_home: home.path().join("steve"),
                codex_home: home.path().join("codex"),
                user_home: home.path().into(),
                version: "test".into(),
            },
        })
        .unwrap();

        let staged_new = upgrader.stage(&node, u_new).await.unwrap();
        assert_eq!(staged_new.phase, "staging");
        let old_after = load(home.path(), "nup_old_staged").unwrap().unwrap();
        assert_eq!(old_after.state.phase, "abandoned");
        assert!(!old_dir.exists(), "superseded staged dir must be removed");

        // Wait for the spawned staging task to settle before mutating the next fixture record.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let cur = load(home.path(), "nup_new_1219").unwrap().unwrap();
            if cur.state.phase == "staged" {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "new upgrade did not finish staging: {:?}",
                cur.state
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Switching records are past pre-switch cancellation and must still return Busy.
        let u_switching = request("nup_switching_cur", "1.2.20", b"switch-archive");
        save(
            home.path(),
            &Record {
                state: NodeUpgradeState {
                    operation: u_switching.operation.clone(),
                    phase: "switching".into(),
                    version: "1.2.20".into(),
                    previous: Some("1.0.0".into()),
                    error: None,
                    failure: None,
                    updated: Timestamp(2),
                },
                request: u_switching,
                release: Some(home.path().join("releases/1.2.20")),
                previous_release: None,
            },
        )
        .unwrap();
        let u_blocked = request("nup_blocked", "1.2.21", &bytes);
        let busy = upgrader.stage(&node, u_blocked).await.unwrap_err();
        assert_eq!(busy.code, Code::Busy);
        node.shutdown().await;
    }
}
