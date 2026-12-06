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

use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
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
/// Inactivity limit with zero newly received bytes before HTTP staging gives up (matches Hub's
/// 10-minute inactivity watchdog).
const STALL_PATIENCE: Duration = Duration::from_secs(10 * 60);
/// Hard cap on reconnect-only HTTP loops delivering zero newly received bytes.
const MAX_RECONNECT_WITHOUT_BYTES: Duration = STALL_PATIENCE;
/// Initial exponential backoff delay between transient download reconnects.
const BACKOFF_INITIAL: Duration = Duration::from_secs(2);
/// Maximum exponential backoff delay between transient download reconnects; kept well below
/// [`STALL_PATIENCE`] even when added to [`crate::dial::DOWNLOAD_READ_TIMEOUT`].
pub(crate) const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// Minimum interval between best-effort `POST /node/upgrades/{operation}/progress` reports
/// (stays comfortably under the Hub's 1-per-10 s GCRA token bucket).
const PROGRESS_REPORT_INTERVAL: Duration = Duration::from_secs(15);
/// Read buffer size when re-hashing an existing `.partial-<sha256>` file before resuming.
const PARTIAL_HASH_BUF_BYTES: usize = 256 * 1024;
/// Maximum response body size inspected for a structured `clock_skew` JSON payload on `403`.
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
    lock: tokio::sync::Mutex<()>,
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
            lock: tokio::sync::Mutex::new(()),
        }))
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
        if records(&self.home).iter().any(|r| !r.state.is_terminal()) {
            return Err(err(Code::Busy, "another upgrade is unfinished"));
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
            #[cfg(test)]
            tailcat_program: None,
        };
        let mut r = Record {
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
        save(&self.home, &r).map_err(|e| err(Code::Internal, e.to_string()))?;
        let state = r.state.clone();
        let home = self.home.clone();
        tokio::spawn(async move {
            match stage_release(&home, &download_cfg, &r.request).await {
                Ok(release) => {
                    r.release = Some(release);
                    set_phase(&home, &mut r, "staged", None, None);
                }
                Err(e) => {
                    tracing::warn!("node upgrade {op}: {}", e.message);
                    set_phase(&home, &mut r, "failed", Some(e.message), Some(*e.failure));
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
        if r.state.phase != "staged" {
            return Ok(r.state);
        }
        let staged = r.release.clone().unwrap_or_default();
        if s.abandon {
            if staged.starts_with(self.home.join("releases")) && staged != self.release {
                let _ = std::fs::remove_dir_all(&staged);
            }
            set_phase(&self.home, &mut r, "abandoned", None, None);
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
            stall_patience: MAX_RECONNECT_WITHOUT_BYTES,
            backoff_initial: BACKOFF_INITIAL,
            backoff_max: BACKOFF_MAX,
            progress_interval: PROGRESS_REPORT_INTERVAL,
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
    #[cfg(test)]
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

#[derive(Deserialize)]
struct ClockSkewResponse {
    error: String,
    hub_ms: i64,
}

fn partial_path(releases: &Path, sha256_lower: &str) -> PathBuf {
    releases.join(format!(".partial-{sha256_lower}"))
}

fn download_failed_error(
    offset: Option<u64>,
    total: Option<u64>,
    msg: impl Into<String>,
) -> StageError {
    let message = msg.into();
    let mut failure = NodeUpgradeFailure::new(
        NodeUpgradeStep::Staging,
        NodeUpgradeFailureCode::DownloadFailed,
        false,
    );
    failure.path = Some(NodeUpgradeTransferPath::Http);
    failure.done = offset;
    failure.offset = offset;
    failure.total = total;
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

fn download_stall_error(offset: u64, total: u64, elapsed: Duration) -> StageError {
    let secs = elapsed.as_secs();
    let message =
        format!("fetching stalled at byte {offset} of {total} with no new data for {secs} s");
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
    failure.detail = Some(message.clone());
    StageError {
        message,
        failure: Box::new(failure),
        delete_partial: false,
    }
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
) -> anyhow::Result<crate::dial::HubUpgradeHttp> {
    let plain = cfg.plain_ok;
    #[cfg(test)]
    let tailcat_prog = cfg.tailcat_program.as_deref();
    #[cfg(not(test))]
    let tailcat_prog: Option<&Path> = None;
    crate::dial::hub_upgrade_http(
        &cfg.hub_url,
        cfg.pin.as_deref(),
        plain,
        cfg.timing.connect_timeout,
        cfg.timing.read_timeout,
        tailcat_prog,
    )
    .await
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
                if !meta.is_file() {
                    return Err(download_failed_error(
                        None,
                        Some(expected_size),
                        format!("{} is not a regular file", partial.display()),
                    ));
                }
                if meta.len() > expected_size {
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
                return Err(download_failed_error(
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
                download_failed_error(
                    None,
                    Some(expected_size),
                    format!("opening partial archive: {e}"),
                )
            })?;
        std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o600)).map_err(|e| {
            download_failed_error(
                None,
                Some(expected_size),
                format!("restricting partial archive permissions: {e}"),
            )
        })?;
        let len = file
            .metadata()
            .map_err(|e| {
                download_failed_error(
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
                download_failed_error(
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
            download_failed_error(
                Some(offset),
                Some(expected_size),
                format!("seeking partial archive: {e}"),
            )
        })?;
        Ok((file, hash, offset))
    })
    .await
    .map_err(|e| {
        download_failed_error(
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

async fn post_progress(
    http: &crate::dial::HubUpgradeHttp,
    cfg: &UpgradeDownloadConfig,
    op: &str,
    received: u64,
) -> ProgressReportOutcome {
    let at_ms = now();
    let msg = identity::upgrade_progress_message(&cfg.hub_id, &cfg.node_id, op, at_ms, received);
    let sig_hex = hex::encode(cfg.identity.sign(&msg));
    let url = format!("{}/node/upgrades/{op}/progress", http.base);
    match http
        .progress
        .post(url)
        .header(identity::UPGRADE_FETCH_NODE_HEADER, &cfg.node_id)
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

/// Fetch, check, unpack and verify; the staged release's directory.
async fn stage_release(
    home: &Path,
    cfg: &UpgradeDownloadConfig,
    u: &NodeUpgrade,
) -> Result<PathBuf, StageError> {
    let releases = home.join("releases");
    if let Err(e) = std::fs::create_dir_all(&releases) {
        return Err(download_failed_error(
            None,
            Some(u.size),
            format!("creating releases dir: {e}"),
        ));
    }
    let op = u.operation.as_str();
    let sha_lower = u.sha256.to_ascii_lowercase();
    let partial = partial_path(&releases, &sha_lower);
    let staging = releases.join(format!(".upgrade-{op}"));

    if let Err(e) = fetch_http(cfg, u, &partial, &sha_lower).await {
        if e.delete_partial {
            let _ = std::fs::remove_file(&partial);
        }
        return Err(e);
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
        let message = format!("moving staged release into place: {e}");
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
    Ok(dest)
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
    let msg = if !overflow_or_err && !buf.is_empty() {
        if let Ok(parsed) = serde_json::from_slice::<ClockSkewResponse>(&buf)
            && parsed.error == "clock_skew"
        {
            let delta_s = (parsed.hub_ms - local_ms) / 1000;
            format!(
                "fetching refused (HTTP 403 clock_skew: hub clock {} ms vs node clock {} ms, delta {delta_s} s)",
                parsed.hub_ms, local_ms
            )
        } else {
            "fetching refused (HTTP 403 Forbidden)".to_string()
        }
    } else {
        "fetching refused (HTTP 403 Forbidden)".to_string()
    };
    download_failed_error(Some(offset), Some(total), msg)
}

async fn fetch_http(
    cfg: &UpgradeDownloadConfig,
    u: &NodeUpgrade,
    partial: &Path,
    sha_lower: &str,
) -> Result<(), StageError> {
    let started = Instant::now();
    let (mut file, mut hash, mut offset) =
        open_and_hash_partial(partial.to_path_buf(), u.size).await?;
    if offset == u.size {
        let actual = hex::encode(hash.finalize());
        if actual == sha_lower {
            metrics::histogram!(
                "steve_node_upgrade_http_duration_seconds",
                "outcome" => "cached_partial",
            )
            .record(started.elapsed().as_secs_f64());
            return Ok(());
        }
        return Err(checksum_mismatch_error(
            offset,
            u.size,
            sha_lower.to_string(),
            actual,
        ));
    }

    let op = u.operation.as_str();
    let mut http: Option<crate::dial::HubUpgradeHttp> = None;
    let mut last_new_byte = tokio::time::Instant::now();
    let mut backoff = cfg.timing.backoff_initial;
    let mut last_progress_at = tokio::time::Instant::now();
    let mut last_reported: Option<u64> = None;

    while offset < u.size {
        let remaining = cfg
            .timing
            .stall_patience
            .saturating_sub(last_new_byte.elapsed());
        if remaining.is_zero() {
            metrics::histogram!(
                "steve_node_upgrade_http_duration_seconds",
                "outcome" => "stall",
            )
            .record(started.elapsed().as_secs_f64());
            return Err(download_stall_error(
                offset,
                u.size,
                last_new_byte.elapsed(),
            ));
        }

        if let Some(h) = http.as_mut()
            && let Some(t) = h.tunnel.as_mut()
            && !t.alive()
        {
            http = None;
        }
        if http.is_none() {
            match tokio::time::timeout(remaining, open_upgrade_http(cfg)).await {
                Ok(Ok(h)) => http = Some(h),
                Ok(Err(e)) => {
                    tracing::debug!("node upgrade {op}: opening HTTP download failed: {e:#}");
                    metrics::counter!("steve_node_upgrade_http_retries_total").increment(1);
                    let wait = backoff.min(remaining);
                    if !wait.is_zero() {
                        tokio::time::sleep(wait).await;
                    }
                    backoff = (backoff * 2).min(cfg.timing.backoff_max);
                    continue;
                }
                Err(_) => {
                    metrics::histogram!(
                        "steve_node_upgrade_http_duration_seconds",
                        "outcome" => "stall",
                    )
                    .record(started.elapsed().as_secs_f64());
                    return Err(download_stall_error(
                        offset,
                        u.size,
                        last_new_byte.elapsed(),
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

        let mut resp = match tokio::time::timeout(remaining, req.send()).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                tracing::debug!("node upgrade {op}: GET failed at {offset}: {e}");
                metrics::counter!("steve_node_upgrade_http_retries_total").increment(1);
                http = None;
                let wait = backoff.min(remaining);
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
                backoff = (backoff * 2).min(cfg.timing.backoff_max);
                continue;
            }
            Err(_) => {
                metrics::histogram!(
                    "steve_node_upgrade_http_duration_seconds",
                    "outcome" => "stall",
                )
                .record(started.elapsed().as_secs_f64());
                return Err(download_stall_error(
                    offset,
                    u.size,
                    last_new_byte.elapsed(),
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
            metrics::histogram!(
                "steve_node_upgrade_http_duration_seconds",
                "outcome" => "conflict",
            )
            .record(started.elapsed().as_secs_f64());
            return Err(download_failed_error(
                Some(offset),
                Some(u.size),
                "fetching stopped: upgrade is no longer staging (HTTP 409 Conflict)",
            ));
        }
        if status == reqwest::StatusCode::FORBIDDEN {
            metrics::histogram!(
                "steve_node_upgrade_http_duration_seconds",
                "outcome" => "forbidden",
            )
            .record(started.elapsed().as_secs_f64());
            return Err(read_clock_skew_detail(resp, offset, u.size).await);
        }
        if status.is_redirection() {
            return Err(download_failed_error(
                Some(offset),
                Some(u.size),
                format!(
                    "the paired hub returned an unexpected redirect ({status}); refusing to follow"
                ),
            ));
        }
        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            let server_total = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_unsatisfiable_total);
            return Err(size_mismatch_error(
                offset,
                server_total.unwrap_or(u.size),
                format!("the partial archive size ({offset}) cannot be resumed (HTTP 416)"),
            ));
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS
            || status == reqwest::StatusCode::REQUEST_TIMEOUT
            || status.is_server_error()
        {
            let retry_after = (status == reqwest::StatusCode::TOO_MANY_REQUESTS)
                .then(|| parse_retry_after(resp.headers()))
                .flatten()
                .map(|d| d.min(cfg.timing.backoff_max));
            let wait = retry_after
                .map_or(backoff, |ra| backoff.max(ra))
                .min(remaining);
            tracing::debug!("node upgrade {op}: transient HTTP {status} at {offset}");
            metrics::counter!("steve_node_upgrade_http_retries_total").increment(1);
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
            backoff = (backoff * 2).min(cfg.timing.backoff_max);
            continue;
        }
        if !matches!(
            status,
            reqwest::StatusCode::OK | reqwest::StatusCode::PARTIAL_CONTENT
        ) {
            return Err(download_failed_error(
                Some(offset),
                Some(u.size),
                format!("fetching failed with terminal status {status}"),
            ));
        }

        if let Some(etag) = resp.headers().get(reqwest::header::ETAG) {
            let valid = etag
                .to_str()
                .ok()
                .is_some_and(|raw| etag_matches(raw, sha_lower));
            if !valid {
                return Err(download_failed_error(
                    Some(offset),
                    Some(u.size),
                    "the hub served an ETag differing from the offered SHA256",
                ));
            }
        }

        if status == reqwest::StatusCode::OK {
            if let Some(cl) = resp.content_length()
                && cl != u.size
            {
                return Err(size_mismatch_error(
                    cl,
                    u.size,
                    format!(
                        "the archive's size ({cl}) differs from the offer ({})",
                        u.size
                    ),
                ));
            }
            if offset > 0 {
                file = reset_partial_blocking(file).await.map_err(|e| {
                    download_failed_error(
                        Some(offset),
                        Some(u.size),
                        format!("resetting partial archive after full 200 response: {e}"),
                    )
                })?;
                hash = Sha256::new();
                offset = 0;
                last_reported = None;
            }
        } else {
            let Some(cr_raw) = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
            else {
                return Err(download_failed_error(
                    Some(offset),
                    Some(u.size),
                    "HTTP 206 Partial Content response lacked Content-Range",
                ));
            };
            let Some((start, end, total)) = parse_content_range(cr_raw) else {
                return Err(download_failed_error(
                    Some(offset),
                    Some(u.size),
                    format!("malformed Content-Range header: {cr_raw}"),
                ));
            };
            if total != u.size {
                return Err(size_mismatch_error(
                    total,
                    u.size,
                    format!(
                        "the archive's size ({total}) differs from the offer ({})",
                        u.size
                    ),
                ));
            }
            if start != offset || end < start || end >= total {
                return Err(download_failed_error(
                    Some(offset),
                    Some(u.size),
                    format!("unexpected Content-Range {cr_raw} for local offset {offset}"),
                ));
            }
            let expected_len = end - start + 1;
            if let Some(cl) = resp.content_length()
                && cl != expected_len
            {
                return Err(download_failed_error(
                    Some(offset),
                    Some(u.size),
                    format!(
                        "Content-Length ({cl}) does not match Content-Range span ({expected_len})"
                    ),
                ));
            }
        }

        let mut stream_broken = false;
        loop {
            let chunk_budget = cfg
                .timing
                .stall_patience
                .saturating_sub(last_new_byte.elapsed());
            if chunk_budget.is_zero() {
                metrics::histogram!(
                    "steve_node_upgrade_http_duration_seconds",
                    "outcome" => "stall",
                )
                .record(started.elapsed().as_secs_f64());
                return Err(download_stall_error(
                    offset,
                    u.size,
                    last_new_byte.elapsed(),
                ));
            }
            match tokio::time::timeout(chunk_budget, resp.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    let Some(next_offset) = offset.checked_add(chunk.len() as u64) else {
                        return Err(size_mismatch_error(
                            u64::MAX,
                            u.size,
                            "the archive is larger than offered",
                        ));
                    };
                    if next_offset > u.size {
                        return Err(size_mismatch_error(
                            next_offset,
                            u.size,
                            "the archive is larger than offered",
                        ));
                    }
                    hash.update(&chunk);
                    let chunk_len = chunk.len() as u64;
                    file = write_chunk_blocking(file, chunk).await.map_err(|e| {
                        download_failed_error(
                            Some(offset),
                            Some(u.size),
                            format!("writing partial archive: {e}"),
                        )
                    })?;
                    offset = next_offset;
                    metrics::counter!("steve_node_upgrade_http_bytes_total").increment(chunk_len);
                    last_new_byte = tokio::time::Instant::now();
                    backoff = cfg.timing.backoff_initial;

                    if last_progress_at.elapsed() >= cfg.timing.progress_interval
                        && last_reported != Some(offset)
                    {
                        let client_ref = http.as_ref().expect("live client");
                        match post_progress(client_ref, cfg, op, offset).await {
                            ProgressReportOutcome::Sent => {
                                last_reported = Some(offset);
                            }
                            ProgressReportOutcome::Conflict => {
                                return Err(download_failed_error(
                                    Some(offset),
                                    Some(u.size),
                                    "fetching stopped: upgrade is no longer staging (HTTP 409 Conflict)",
                                ));
                            }
                            ProgressReportOutcome::Transient => {}
                        }
                        last_progress_at = tokio::time::Instant::now();
                    }
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    tracing::debug!("node upgrade {op}: stream interrupted at {offset}: {e}");
                    stream_broken = true;
                    break;
                }
                Err(_) => {
                    metrics::histogram!(
                        "steve_node_upgrade_http_duration_seconds",
                        "outcome" => "stall",
                    )
                    .record(started.elapsed().as_secs_f64());
                    return Err(download_stall_error(
                        offset,
                        u.size,
                        last_new_byte.elapsed(),
                    ));
                }
            }
        }

        if offset < u.size {
            let remaining = cfg
                .timing
                .stall_patience
                .saturating_sub(last_new_byte.elapsed());
            if remaining.is_zero() {
                metrics::histogram!(
                    "steve_node_upgrade_http_duration_seconds",
                    "outcome" => "stall",
                )
                .record(started.elapsed().as_secs_f64());
                return Err(download_stall_error(
                    offset,
                    u.size,
                    last_new_byte.elapsed(),
                ));
            }
            if stream_broken {
                http = None;
            }
            metrics::counter!("steve_node_upgrade_http_retries_total").increment(1);
            let wait = backoff.min(remaining);
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
            backoff = (backoff * 2).min(cfg.timing.backoff_max);
        }
    }

    sync_partial_blocking(file).await.map_err(|e| {
        download_failed_error(
            Some(offset),
            Some(u.size),
            format!("syncing downloaded archive: {e}"),
        )
    })?;
    if offset != u.size {
        return Err(size_mismatch_error(
            offset,
            u.size,
            "the archive's size differs from the offer",
        ));
    }
    let actual = hex::encode(hash.finalize());
    if actual != sha_lower {
        metrics::histogram!(
            "steve_node_upgrade_http_duration_seconds",
            "outcome" => "checksum_mismatch",
        )
        .record(started.elapsed().as_secs_f64());
        return Err(checksum_mismatch_error(
            offset,
            u.size,
            sha_lower.to_string(),
            actual,
        ));
    }
    if last_reported != Some(offset)
        && let Some(ref client_ref) = http
        && matches!(
            post_progress(client_ref, cfg, op, offset).await,
            ProgressReportOutcome::Conflict
        )
    {
        return Err(download_failed_error(
            Some(offset),
            Some(u.size),
            "fetching stopped: upgrade is no longer staging (HTTP 409 Conflict)",
        ));
    }
    metrics::histogram!(
        "steve_node_upgrade_http_duration_seconds",
        "outcome" => "ok",
    )
    .record(started.elapsed().as_secs_f64());
    Ok(())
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

    struct HttpTestServer {
        url: String,
        requests: Arc<std::sync::Mutex<Vec<RecordedReq>>>,
        stop: Arc<std::sync::atomic::AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for HttpTestServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            let _ = std::net::TcpStream::connect(self.url.trim_start_matches("http://"));
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> Option<RecordedReq> {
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
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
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
                Err(_) => break,
            };
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(content_len);
        Some(RecordedReq {
            method,
            path,
            headers,
            body,
        })
    }

    fn start_http_server<F>(mut handler: F) -> HttpTestServer
    where
        F: FnMut(usize, &RecordedReq, &mut std::net::TcpStream) + Send + 'static,
    {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let reqs_ref = requests.clone();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_ref = stop.clone();
        let join = std::thread::spawn(move || {
            let mut idx = 0usize;
            while !stop_ref.load(std::sync::atomic::Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if stop_ref.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                let Some(req) = read_http_request(&mut stream) else {
                    continue;
                };
                let cur_idx = idx;
                idx += 1;
                reqs_ref.lock().unwrap().push(req.clone());
                handler(cur_idx, &req, &mut stream);
            }
        });
        HttpTestServer {
            url: format!("http://{addr}"),
            requests,
            stop,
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

    fn fast_timing() -> DownloadTiming {
        DownloadTiming {
            connect_timeout: Duration::from_secs(2),
            read_timeout: Duration::from_millis(80),
            stall_patience: Duration::from_secs(3),
            backoff_initial: Duration::from_millis(20),
            backoff_max: Duration::from_millis(60),
            progress_interval: Duration::from_millis(10),
        }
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
                connect_timeout: Duration::from_secs(5),
                read_timeout: Duration::from_secs(5),
                stall_patience: Duration::from_secs(5),
                backoff_initial: Duration::from_millis(10),
                backoff_max: Duration::from_millis(30),
                progress_interval: Duration::from_secs(60),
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
        assert_eq!(e.failure.code, NodeUpgradeFailureCode::DownloadFailed);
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
            lock: tokio::sync::Mutex::new(()),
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
        assert!(crate::dial::DOWNLOAD_READ_TIMEOUT + BACKOFF_MAX < STALL_PATIENCE);
        assert_eq!(MAX_RECONNECT_WITHOUT_BYTES, STALL_PATIENCE);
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
        let saw_progress = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
        let saw_prog_ref = saw_progress.clone();
        let srv = start_http_server(move |idx, req, stream| {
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
                if idx == 0 {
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
        assert_eq!(*prog.last().unwrap(), bytes.len() as u64);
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
        let srv1 = start_http_server(move |idx, req, stream| {
            if idx == 0 {
                write_archive_response(stream, req, &p1, &sha1, Some(cut));
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let mut cfg1 = dl_cfg(&srv1.url, &id);
        cfg1.timing = fast_timing();
        let err1 = stage_release(home.path(), &cfg1, &u1).await.unwrap_err();
        assert_eq!(err1.failure.code, NodeUpgradeFailureCode::DownloadStall);
        assert_eq!(err1.failure.offset, Some(cut as u64));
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

        // 1. Corrupt partial byte before offset N -> SHA256 mismatch deletes partial.
        let cut = bytes.len() / 2;
        let mut bad_prefix = bytes[..cut].to_vec();
        bad_prefix[0] ^= 0xff;
        std::fs::write(&partial, &bad_prefix).unwrap();
        let sha = u.sha256.clone();
        let payload = bytes.clone();
        let (id, _) = test_identity();
        let srv = start_http_server(move |_idx, req, stream| {
            write_archive_response(stream, req, &payload, &sha, None);
        });
        let cfg = dl_cfg(&srv.url, &id);
        let err = stage_release(home.path(), &cfg, &u).await.unwrap_err();
        assert_eq!(err.failure.code, NodeUpgradeFailureCode::ChecksumMismatch);
        assert!(err.failure.expected_sha256.is_some());
        assert!(err.failure.actual_sha256.is_some());
        assert!(!partial.exists(), "corrupt partial must be removed");

        // 2. Oversized partial -> SizeMismatch and deleted before any HTTP call.
        let mut oversized = bytes.clone();
        oversized.push(0x99);
        std::fs::write(&partial, &oversized).unwrap();
        let err_big = stage_release(home.path(), &cfg, &u).await.unwrap_err();
        assert_eq!(err_big.failure.code, NodeUpgradeFailureCode::SizeMismatch);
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
        let srv = start_http_server(move |_idx, _req, stream| {
            // Reconnects accept cleanly then return empty EOF (zero new bytes).
            let _ = stream.write_all(
                b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });
        let mut cfg = dl_cfg(&srv.url, &id);
        cfg.timing = fast_timing();
        let err = stage_release(home.path(), &cfg, &u).await.unwrap_err();
        assert_eq!(err.failure.code, NodeUpgradeFailureCode::DownloadStall);
        assert_eq!(err.failure.offset, Some(cut as u64));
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

        // 1. HTTP 409 Conflict -> zero retries, partial preserved.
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
        assert_eq!(e409.failure.code, NodeUpgradeFailureCode::DownloadFailed);
        assert_eq!(srv409.requests.lock().unwrap().len(), 1);
        assert!(p409.is_file());

        // 2. HTTP 403 clock_skew -> zero retries, skew detail surfaced, partial preserved.
        let srv_skew = start_http_server(move |_idx, _req, stream| {
            let body = r#"{"error":"clock_skew","hub_ms":1700000000000}"#;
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
        assert_eq!(e_skew.failure.code, NodeUpgradeFailureCode::DownloadFailed);
        assert!(e_skew.message.contains("clock_skew"), "{}", e_skew.message);
        assert_eq!(srv_skew.requests.lock().unwrap().len(), 1);

        // 3. HTTP 302 redirect -> never followed, 1 request only.
        let srv_redir = start_http_server(move |_idx, _req, stream| {
            let _ = stream.write_all(
                b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/evil\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });
        let cfg_redir = dl_cfg(&srv_redir.url, &id);
        let e_redir = stage_release(home.path(), &cfg_redir, &u409)
            .await
            .unwrap_err();
        assert_eq!(e_redir.failure.code, NodeUpgradeFailureCode::DownloadFailed);
        assert!(e_redir.message.contains("redirect"));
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
        let srv = start_http_server(move |idx, req, stream| {
            if idx < 2 && req.path == "/node/upgrades/nup_429" {
                let _ = stream.write_all(
                    b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            } else if req.path == "/node/upgrades/nup_429" {
                write_archive_response(stream, req, &payload, &sha, None);
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let mut cfg = dl_cfg(&srv.url, &id);
        cfg.timing = fast_timing();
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
        let srv = start_http_server(move |_idx, req, stream| {
            if req.path == "/node/upgrades/nup_p409" {
                write_archive_response(stream, req, &payload, &sha, Some(cut));
            } else if req.path == "/node/upgrades/nup_p409/progress" {
                let _ = stream.write_all(
                    b"HTTP/1.1 409 Conflict\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let mut cfg = dl_cfg(&srv.url, &id);
        cfg.timing.progress_interval = Duration::ZERO;
        let err = stage_release(home.path(), &cfg, &u).await.unwrap_err();
        assert_eq!(err.failure.code, NodeUpgradeFailureCode::DownloadFailed);
        assert!(err.message.contains("409"));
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
        let srv = start_http_server(move |idx, req, stream| {
            if req.path == "/node/upgrades/nup_tc" {
                write_archive_response(stream, req, &payload, &sha, (idx == 0).then_some(cut));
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
        let ranges = Arc::new(std::sync::Mutex::new(Vec::<Option<String>>::new()));
        let ranges_seen = Arc::clone(&ranges);
        let mut get_idx = 0usize;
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
            let cur_get = get_idx;
            get_idx += 1;
            if cur_get == 0 {
                write_archive_response(stream, req, &payload, &sha, Some(cut));
                // Exceed fast_timing().read_timeout (80 ms) while holding the socket open.
                std::thread::sleep(Duration::from_millis(250));
            } else {
                write_archive_response(stream, req, &payload, &sha, None);
            }
        });
        let mut cfg = dl_cfg(&srv.url, &id);
        cfg.timing = fast_timing();
        cfg.timing.stall_patience = Duration::from_secs(2);
        let dir = stage_release(home.path(), &cfg, &u).await.unwrap();
        assert_eq!(dir, home.path().join("releases/1.2.3"));
        assert!(dir.join("bin/steve-node").is_file());
        assert_eq!(
            ranges.lock().unwrap().clone(),
            vec![None, Some(format!("bytes={cut}-"))]
        );
    }
}
