//! Plugins: what is not part of Steve, installed from a plugin library: programs run beside the Hub
//! as processes of their own (`provider` / `driver`), or data the web client reads (`theme`). A
//! plugin never links into the Hub; it is reached through Steve's documented contracts, so one
//! that crashes or is removed leaves the Hub as it was.
//!
//! # A plugin library (`steve-store.json`, format v2)
//!
//! A library is whatever serves an index file, `steve-store.json` (`store: 2`). Its address is:
//!
//! - `https://github.com/<owner>/<repo>` (or `<owner>/<repo>`): the file at the root of the
//!   repository's default branch (public or private with a Vault-stored Bearer token);
//! - the `https://` address of the index file itself (plain `http://` only on `127.0.0.1`/`::1`);
//! - an absolute directory on the Hub's machine with the file in it.
//!
//! Each plugin declares one of three kinds (`provider`, `driver`, `theme`), platform-agnostic
//! capabilities (`capabilities[]`), `latest`, and up to 5 immutable `versions[]` carrying a single
//! integer `protocol`, optional `min_hub`, `changelog`, `config`, optional bundled `companion`
//! upstream daemon specification, and per-target `artifacts`.
//!
//! # Running a provider plugin (`kind: "provider"`, `protocol: 2`)
//!
//! Connecting a provider plugin makes one *instance*: non-secret settings in `instance.json`,
//! secret settings encrypted in the system Vault, one Hub-allocated `0600` Unix Domain Socket
//! (`<STEVE_HOME>/run/p-<12hex>.sock`, or a short user-private runtime fallback), one supervised
//! process, and one `channel.v2` external connection. The Hub starts `entry` with these variables
//! and nothing else of its own environment:
//!
//! | Variable | Meaning |
//! |---|---|
//! | `STEVE_PLUGIN_SOCK` | absolute path to the `0600` Unix Domain Socket serving `channel.v2` NDJSON + `SMV2` media |
//! | `STEVE_PLUGIN_CONFIG` | read-only pipe path (`/dev/fd/3` on Unix) delivering merged non-secret + Vault-decrypted settings (never on disk) |
//! | `STEVE_PLUGIN_DATA` | a directory that is the instance's to write (also its working directory) |
//! | `STEVE_PLUGIN_SUPERVISED` | `1`: the Hub holds standard input open; exit when it reaches EOF |
//! | `STEVE_PLUGIN_COMPANION_ENDPOINT` | optional (`unix://<path>` or `http://127.0.0.1:<port>`) when a companion daemon is bundled |
//! | `STEVE_PLUGIN_COMPANION_TOKEN_FILE` | optional read-only pipe (`/dev/fd/5` on Unix) carrying the internal companion bearer token |
//!
//! # Bundled companion upstream daemons
//!
//! A plugin version may declare a `companion` executable packaged inside the same archive. The Hub
//! supervises it alongside the plugin (either `shared` across the plugin's instances or
//! `per_instance`), passing `STEVE_COMPANION_LISTEN`, `STEVE_COMPANION_DATA` (preserved across
//! upgrades/rollbacks), `STEVE_COMPANION_SUPERVISED=1`, `STEVE_COMPANION_CONFIG` (`/dev/fd/3`),
//! and `STEVE_COMPANION_TOKEN_FILE` (`/dev/fd/4`). Companion secrets stay in the system Vault.
//! Upgrades restart and health-check the companion first, then dependent plugin instances, rolling
//! both back atomically on failure.
//!
//! # On disk
//!
//! Under `<STEVE_HOME>/plugins`: `stores.json` (libraries, ETag and cached v2 indexes; private
//! library tokens live only in the system Vault), `installed.lock.json` (lockfile of installed
//! current/previous versions and sha256), `installed/<store>/<plugin>/` (`installed.json` plus up
//! to two unpacked versions: `current` and `previous` for instant rollback and auto-rollback),
//! `daemons/<store>/<plugin>/` (`daemon.json` with non-secret settings, persistent `data/`,
//! `companion.log`), and `instances/<id>/` (`instance.json` with non-secret settings only,
//! optional `companion/`, `data/`, `plugin.log`).

pub mod api;
pub mod audit;
pub mod companion;
pub mod index;
mod install;
pub mod mcp;
pub mod run;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use steve_channels::adapters::ext_ws::wire::Identity;
use steve_modules::accounts::connections::Connections;
use steve_modules::{Caller, Modules};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use self::companion::{CompanionState, RuntimeEndpoint};
use self::index::{
    Address, CompanionScope, CompanionSpec, Field, Index, Plugin, PluginMeta, PluginVersion,
};
use self::install::{FetchedIndex, InstallArgs};
use self::run::{Role, Runner, Spec, Status};

/// The library a new installation starts with.
pub const OFFICIAL_LIBRARY: &str = "https://github.com/Infranite/steve-extensions";
/// Another first library, or `off` for none. Read only until the owner changes the list.
pub const LIBRARY_VAR: &str = "STEVE_PLUGIN_LIBRARY";
/// Set to `off` to disable automatic background library index sync.
pub const AUTO_SYNC_VAR: &str = "STEVE_PLUGIN_AUTO_SYNC";

/// How long a plugin gets to start listening when it is connected.
const READY_WITHIN: Duration = Duration::from_secs(20);
/// How long an upgraded plugin instance gets to become ready before auto-rolling back.
const UPGRADE_READY_WITHIN: Duration = Duration::from_secs(20);
/// Per-companion probe budget used during periodic background `reconcile` (run OUTSIDE the
/// `change` lock so a hung companion can never starve owner actions or disconnect cleanup).
const RECONCILE_COMPANION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Startup delay before auto-syncing unread libraries (within the 60s boot SLA).
const STORE_SYNC_STARTUP_DELAY: Duration = Duration::from_secs(15);
/// Periodic background ETag refresh cadence for registered libraries.
const STORE_SYNC_INTERVAL: Duration = Duration::from_secs(6 * 3600);
/// Initial backoff before retrying failed lockfile package rehydration after a transient startup
/// outage (e.g. network or private library temporarily unreachable).
const LOCK_RESTORE_INITIAL_BACKOFF: Duration = Duration::from_secs(30);
/// Upper bound on exponential backoff between lockfile restore retries.
const LOCK_RESTORE_MAX_BACKOFF: Duration = Duration::from_secs(30 * 60);
/// An instance left without a connection for this long was a connect that never finished.
const ORPHAN_AFTER_MS: u64 = 10 * 60 * 1000;
const MAX_STORES: usize = 20;
const MAX_VALUE_BYTES: usize = 8 * 1024;
const MAX_AUTH_TOKEN_BYTES: usize = 4096;
const LOCKFILE_FORMAT: u32 = 2;
/// Maximum byte length inspected when checking whether an `installed.json` or `instance.json`
/// deserializes as v2 (matches [`index::MAX_INDEX_BYTES`]).
const MAX_LEFTOVER_MANIFEST_BYTES: u64 = 1024 * 1024;
/// Maximum UTF-8 byte length of a single directory name under `plugins/installed/` or `plugins/instances/`.
const MAX_LEFTOVER_SEGMENT_BYTES: usize = 255;
/// Maximum number of non-dot directory entries inspected across `plugins/installed/` and
/// `plugins/instances/` during one leftover scan so huge directories cannot stall `GET /plugins`
/// or startup scanning.
const MAX_LEFTOVER_SCAN_ENTRIES: usize = 512;
/// Maximum per-entry startup warning log lines emitted for detected plugin leftovers before
/// collapsing the remainder into a single summary warning.
const MAX_LEFTOVER_STARTUP_WARN_LOGS: usize = 20;

/// Reserved system-vault field label anchoring a plugin instance's Vault credential item even when
/// the plugin declares zero secret settings. Starts with `_`, so it cannot collide with any plugin
/// setting key (`index::id_ok`).
pub(crate) const VAULT_INSTANCE_MARKER_KEY: &str = "__plugin_instance";
/// Reserved system-vault field label storing a private library's Bearer auth token.
const VAULT_STORE_TOKEN_KEY: &str = "__store_token";
/// Prefix for system-vault credential items holding plugin instance secrets.
const PLUGIN_VAULT_TITLE_PREFIX: &str = "plugin:";
/// Prefix for system-vault credential items holding private plugin library auth tokens.
const STORE_VAULT_TITLE_PREFIX: &str = "plugin-store:";
/// Purpose recorded in the Vault secret-use log when decrypting secrets to launch a plugin.
const PLUGIN_START_SECRET_PURPOSE: &str = "plugin.start";
/// Purpose recorded in the Vault secret-use log when fetching a private plugin library.
const STORE_AUTH_SECRET_PURPOSE: &str = "plugin.store.sync";

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Stable machine error code returned in `/api/plugins` when `stores.json`'s library list fails
/// strict parsing.
pub const STORE_LIST_INVALID_CODE: &str = "invalid_store_list";

/// Structured store-level sync/cache error code surfaced on a library entry in `GET /api/plugins`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreErrorCode {
    StaleIndexCache,
}

/// Typed failure reading or strictly parsing `<STEVE_HOME>/plugins/stores.json` library list
/// metadata (never carries filesystem paths so API responses remain safe for clients).
#[derive(Debug, thiserror::Error)]
pub enum StoresFileError {
    #[error("plugin library list is invalid: {detail}")]
    InvalidList { detail: String },
    #[error("could not read plugin library list: {0}")]
    Io(#[from] std::io::Error),
}

/// A library the owner added. Private library credentials are never stored here—only a Vault
/// item reference (`auth_item`, `auth_ws`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoreRec {
    pub id: String,
    pub address: String,
    pub added: u64,
    /// When its index was last read (or confirmed unchanged via 304) successfully.
    #[serde(default)]
    pub checked: Option<u64>,
    /// Why the last read (or stale cache discard) failed; a previously valid cached index stays.
    #[serde(default)]
    pub error: Option<String>,
    /// Structured error code for recoverable library issues (such as a discarded stale cache).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<StoreErrorCode>,
    /// True when the library has no usable cached v2 index and should be fetched on next sync.
    #[serde(default, skip_serializing_if = "is_false")]
    pub needs_refresh: bool,
    /// Last HTTP `ETag` returned by this library for conditional refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    /// Whether this library uses a Vault-backed Bearer token.
    #[serde(default, skip_serializing_if = "is_false")]
    pub private: bool,
    /// System Vault item holding the library's Bearer token (never persisted in `stores.json`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_item: Option<String>,
    /// Workspace owning `auth_item`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_ws: Option<String>,
    #[serde(default)]
    pub index: Option<Index>,
}

/// Strict library-list entry deserialized before inspecting the disposable cached `index`.
#[derive(Debug, Deserialize)]
struct RawStoreRec {
    id: String,
    address: String,
    added: u64,
    #[serde(default)]
    checked: Option<u64>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_code: Option<StoreErrorCode>,
    #[serde(default)]
    needs_refresh: bool,
    #[serde(default)]
    etag: Option<String>,
    #[serde(default)]
    private: bool,
    #[serde(default)]
    auth_item: Option<String>,
    #[serde(default)]
    auth_ws: Option<String>,
    #[serde(default)]
    index: Option<Value>,
}

struct DiscardedStoreCache {
    store_id: String,
    detail: String,
}

fn parse_stores_json_with_diagnostics(
    bytes: &[u8],
) -> std::result::Result<(Vec<StoreRec>, Vec<DiscardedStoreCache>), StoresFileError> {
    let raw_list: Vec<RawStoreRec> =
        serde_json::from_slice(bytes).map_err(|e| StoresFileError::InvalidList {
            detail: e.to_string(),
        })?;
    let mut seen_ids = BTreeSet::new();
    let mut out = Vec::with_capacity(raw_list.len());
    let mut discarded = Vec::new();
    for raw in raw_list {
        if !index::id_ok(&raw.id) {
            return Err(StoresFileError::InvalidList {
                detail: format!("plugin library id {:?} is invalid", raw.id),
            });
        }
        if !seen_ids.insert(raw.id.clone()) {
            return Err(StoresFileError::InvalidList {
                detail: format!("duplicate plugin library id {:?}", raw.id),
            });
        }
        if Address::parse(&raw.address).is_err() {
            return Err(StoresFileError::InvalidList {
                detail: format!("plugin library {:?} has an invalid address", raw.id),
            });
        }
        if raw.auth_item.is_some() != raw.auth_ws.is_some() {
            return Err(StoresFileError::InvalidList {
                detail: format!(
                    "plugin library {:?} has an incomplete Vault auth reference",
                    raw.id
                ),
            });
        }
        if raw
            .auth_item
            .as_deref()
            .is_some_and(|s| s.trim().is_empty())
            || raw.auth_ws.as_deref().is_some_and(|s| s.trim().is_empty())
        {
            return Err(StoresFileError::InvalidList {
                detail: format!(
                    "plugin library {:?} has an empty Vault auth reference",
                    raw.id
                ),
            });
        }
        if raw.private && raw.auth_item.is_none() {
            return Err(StoresFileError::InvalidList {
                detail: format!(
                    "private plugin library {:?} is missing its Vault auth reference",
                    raw.id
                ),
            });
        }
        let private = raw.private || raw.auth_item.is_some();

        let (checked, error, error_code, needs_refresh, etag, index) = match raw.index {
            None => (
                raw.checked,
                raw.error,
                raw.error_code,
                raw.needs_refresh || raw.checked.is_none(),
                None,
                None,
            ),
            Some(val) => match index::parse_value(val) {
                Ok(parsed) => (
                    raw.checked,
                    raw.error,
                    raw.error_code,
                    raw.needs_refresh || raw.checked.is_none(),
                    raw.etag,
                    Some(parsed),
                ),
                Err(err) => {
                    let detail = strip_url_queries(&format!("{err:#}"));
                    discarded.push(DiscardedStoreCache {
                        store_id: raw.id.clone(),
                        detail: detail.clone(),
                    });
                    (
                        None,
                        Some(detail),
                        Some(StoreErrorCode::StaleIndexCache),
                        true,
                        None,
                        None,
                    )
                }
            },
        };

        out.push(StoreRec {
            id: raw.id,
            address: raw.address,
            added: raw.added,
            checked,
            error,
            error_code,
            needs_refresh,
            etag,
            private,
            auth_item: raw.auth_item,
            auth_ws: raw.auth_ws,
            index,
        });
    }
    Ok((out, discarded))
}

fn parse_stores_json(bytes: &[u8]) -> std::result::Result<Vec<StoreRec>, StoresFileError> {
    parse_stores_json_with_diagnostics(bytes).map(|(stores, _)| stores)
}

/// One unpacked version of an installed plugin (either `current` or cached `previous`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledVersion {
    pub plugin: PluginMeta,
    pub version: PluginVersion,
    pub sha256: String,
    pub installed: u64,
}

/// What is installed of one plugin: `current` active version plus an optional cached `previous`
/// version for instant manual rollback and automatic rollback on failed upgrade.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Installed {
    pub store: String,
    pub current: InstalledVersion,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<InstalledVersion>,
}

/// Backup-friendly lockfile (`<STEVE_HOME>/plugins/installed.lock.json`) recording every
/// installed plugin's current and previous version + sha256 so binaries do not need to be backed up.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LockedPlugin {
    pub store: String,
    pub id: String,
    pub kind: String,
    pub current_version: String,
    pub current_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_sha256: Option<String>,
    pub installed: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstalledLock {
    pub format: u32,
    pub plugins: Vec<LockedPlugin>,
}

/// Outcome of rehydrating missing plugin binaries from `installed.lock.json` after a restore.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LockRestoreReport {
    pub restored: Vec<(String, String, String)>,
    pub failed: Vec<(String, String, String)>,
    /// Subset of `failed` entries that failed due to transient conditions (network or library
    /// temporarily unavailable) and should be retried with bounded backoff.
    pub retryable: Vec<(String, String)>,
}

/// Typed lockfile restore failure distinguishing retryable transient outages from permanent
/// lockfile or manifest incompatibilities (such as `sha256` mismatch or unsupported Hub version).
enum RestoreFailure {
    Transient(anyhow::Error),
    Permanent(anyhow::Error),
}

impl RestoreFailure {
    fn error(&self) -> &anyhow::Error {
        match self {
            Self::Transient(e) | Self::Permanent(e) => e,
        }
    }

    fn is_transient(&self) -> bool {
        matches!(self, Self::Transient(_))
    }
}

/// One connected `channel.v2` provider plugin: whose it is, its Hub-allocated Unix socket path,
/// its non-secret settings, and the system Vault item holding its secret settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Instance {
    pub id: String,
    pub store: String,
    pub plugin: String,
    pub ws: String,
    pub me: String,
    /// Hub-allocated `0600` Unix Domain Socket path (`<STEVE_HOME>/run/p-<12hex>.sock` or short
    /// user-private fallback).
    pub socket: String,
    /// Non-secret settings only (`Field.secret == false`). Secret fields never touch disk.
    #[serde(default)]
    pub config: BTreeMap<String, String>,
    /// System vault item id holding `Field.secret == true` settings.
    pub secret_item: String,
    /// Set once the connection is made.
    #[serde(default)]
    pub connection: Option<String>,
    pub created: u64,
}

/// Category of an unsupported pre-v2 (or non-v2-deserializable) plugin entry left on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeftoverKind {
    Install,
    Instance,
}

impl LeftoverKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Instance => "instance",
        }
    }
}

/// Low-cardinality classification explaining why a disk entry under `plugins/installed/` or
/// `plugins/instances/` is not a usable v2 plugin install or instance. No pre-v2 file contents
/// are parsed or returned, and no host filesystem paths are exposed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeftoverReason {
    /// Expected v2 manifest (`installed.json` or `instance.json`) is absent.
    MissingManifest,
    /// Directory entry or manifest is a symlink, wrong file type, or denied by permissions.
    Unreadable,
    /// Manifest or directory could not be read due to a transient/non-deterministic I/O error
    /// (for example `EMFILE`, `ENFILE`, `EIO`, `EINTR`, `EAGAIN`, `ENOMEM`, `EBUSY`, `ETIMEDOUT`);
    /// refused for deletion to avoid destroying an active plugin.
    TemporarilyUnreadable,
    /// Manifest could not be deserialized as v2 `Installed` or `Instance` (or exceeded size cap).
    InvalidManifest,
    /// Directory name violates v2 identifier rules (`index::id_ok`).
    InvalidId,
}

impl LeftoverReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MissingManifest => "missing_manifest",
            Self::Unreadable => "unreadable",
            Self::TemporarilyUnreadable => "temporarily_unreadable",
            Self::InvalidManifest => "invalid_manifest",
            Self::InvalidId => "invalid_id",
        }
    }

    /// Whether entries with this classification are eligible for owner deletion once active
    /// runtime/reference guards pass. Transient I/O failures fail closed (`false`).
    pub const fn is_removable(self) -> bool {
        !matches!(self, Self::TemporarilyUnreadable)
    }
}

/// One detected non-v2 entry under `<STEVE_HOME>/plugins/installed/` or `plugins/instances/`.
///
/// Leftovers are never started by `reconcile`; the instance owner may only remove entries marked
/// `removable: true`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginLeftover {
    pub kind: LeftoverKind,
    /// Stable display and audit target (`<store>/<plugin>` for installs, `<id>` for instances).
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub reason: LeftoverReason,
    /// `false` when manifest probing hit a transient I/O error or the entry is still running /
    /// referenced by a live instance or connection secret.
    pub removable: bool,
}

/// Typed identifier accepted by `POST /plugins/leftovers/remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LeftoverTarget {
    Install { store: String, plugin: String },
    Instance { id: String },
}

/// Summary returned after successfully removing an unsupported plugin leftover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RemoveLeftoverResult {
    pub revoked_vault_items: usize,
}

enum EntryProbe {
    Missing,
    NotTracked,
    ValidV2,
    Leftover {
        entry: PluginLeftover,
        io_kind: Option<std::io::ErrorKind>,
    },
}

fn safe_entry_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_LEFTOVER_SEGMENT_BYTES
        && s != "."
        && s != ".."
        && !s.starts_with('.')
        && !s.contains('/')
        && !s.contains('\\')
        && !s.contains('\0')
        && !s.chars().any(char::is_control)
}

/// Classifies filesystem errors while probing a leftover directory or v2 manifest.
///
/// Fails closed: only deterministic non-v2 conditions (`NotFound`, symlink/non-regular file OS
/// errors, and `PermissionDenied`) stay removable; every other I/O error (`EMFILE`, `ENFILE`,
/// `EIO`, `Interrupted`, `WouldBlock`, `OutOfMemory`, `ResourceBusy`, `TimedOut`, etc.) is mapped
/// to [`LeftoverReason::TemporarilyUnreadable`].
fn classify_manifest_io_error(
    err: &std::io::Error,
) -> (LeftoverReason, Option<std::io::ErrorKind>) {
    if err.kind() == std::io::ErrorKind::NotFound {
        return (LeftoverReason::MissingManifest, None);
    }
    #[cfg(unix)]
    if matches!(
        err.raw_os_error(),
        Some(libc::ELOOP | libc::EISDIR | libc::ENXIO | libc::EOPNOTSUPP)
    ) {
        return (LeftoverReason::Unreadable, None);
    }
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        return (
            LeftoverReason::Unreadable,
            Some(std::io::ErrorKind::PermissionDenied),
        );
    }
    (LeftoverReason::TemporarilyUnreadable, Some(err.kind()))
}

/// Checks strictly whether `path` is a bounded regular file that deserializes as `T`.
///
/// On Unix, opens directly with `O_NOFOLLOW | O_NONBLOCK` and validates `fstat` (`file.metadata()`)
/// so symlinks are never followed across a stat-then-open race and FIFOs/special files never block.
/// Never inspects or returns pre-v2 file contents.
fn probe_v2_manifest<T: serde::de::DeserializeOwned>(
    path: &Path,
) -> std::result::Result<(), (LeftoverReason, Option<std::io::ErrorKind>)> {
    use std::io::Read as _;

    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| classify_manifest_io_error(&e))?
    };
    #[cfg(not(unix))]
    let file = {
        let meta = std::fs::symlink_metadata(path).map_err(|e| classify_manifest_io_error(&e))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err((LeftoverReason::Unreadable, None));
        }
        if meta.len() > MAX_LEFTOVER_MANIFEST_BYTES {
            return Err((LeftoverReason::InvalidManifest, None));
        }
        std::fs::File::open(path).map_err(|e| classify_manifest_io_error(&e))?
    };
    let meta = file
        .metadata()
        .map_err(|e| classify_manifest_io_error(&e))?;
    if !meta.file_type().is_file() {
        return Err((LeftoverReason::Unreadable, None));
    }
    if meta.len() > MAX_LEFTOVER_MANIFEST_BYTES {
        return Err((LeftoverReason::InvalidManifest, None));
    }
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_LEFTOVER_MANIFEST_BYTES) as usize);
    file.take(MAX_LEFTOVER_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| classify_manifest_io_error(&e))?;
    if bytes.len() as u64 > MAX_LEFTOVER_MANIFEST_BYTES {
        return Err((LeftoverReason::InvalidManifest, None));
    }
    serde_json::from_slice::<T>(&bytes)
        .map(|_| ())
        .map_err(|_| (LeftoverReason::InvalidManifest, None))
}

/// Ensures `base` and every ancestor directory listed in `segments` exist as real directories
/// (never symlinks) so deletion cannot traverse outside `<STEVE_HOME>/plugins/`.
fn check_no_symlink_ancestors(base: &Path, segments: &[&str]) -> std::result::Result<(), Refused> {
    let mut cur = base.to_path_buf();
    for step in std::iter::once(None).chain(segments.iter().copied().map(Some)) {
        if let Some(seg) = step {
            cur.push(seg);
        }
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() || !m.file_type().is_dir() => {
                return Err(Refused::rule(steve_i18n::t!(
                    "hub.plugins.leftover_invalid_id"
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Refused::NotFound(steve_i18n::t!(
                    "hub.plugins.leftover_not_found"
                )));
            }
            Err(e) => {
                tracing::error!(error = %e, "failed checking plugin leftover ancestor directory");
                return Err(Refused::Rule(
                    500,
                    steve_i18n::t!("hub.plugins.leftover_remove_failed"),
                ));
            }
        }
    }
    Ok(())
}

/// Removes a leftover entry without following symlinks.
fn remove_leftover_path(path: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || meta.file_type().is_file() {
        std::fs::remove_file(path)
    } else {
        remove_dir_tree(path)
    }
}

fn record_leftover_removal_metric(kind: LeftoverKind, result: &'static str) {
    metrics::counter!(
        "steve_plugin_leftover_removals_total",
        "kind" => kind.as_str(),
        "result" => result
    )
    .increment(1);
}

/// Validated plugin settings split by sensitivity so secrets never reach disk.
struct CheckedValues {
    plain: BTreeMap<String, String>,
    secrets: BTreeMap<String, Zeroizing<String>>,
}

/// Companion state auto-provisioned during an owner-triggered version switch when a new version
/// introduces (or switches scope to) a companion with zero required fields; reverted if the
/// candidate fails readiness.
struct ProvisionedCompanion {
    runner_id: String,
    root_subdir: &'static str,
    dir: PathBuf,
    prev_state: Option<CompanionState>,
    ws: String,
    actor: String,
    secret_item: String,
}

/// Realigned companion state computed in memory while probing an upgrade/rollback candidate and
/// committed to disk only after both companion and plugin readiness succeed.
struct RealignedCompanion {
    root_subdir: &'static str,
    dir: PathBuf,
    state: CompanionState,
}

/// Target metadata for probing companion readiness outside `self.0.change`.
struct CompanionProbeTarget {
    runner_id: String,
    store: String,
    plugin: String,
    companion: String,
    scope: CompanionScope,
    dir: PathBuf,
}

/// Why a request was refused, as the API answers it.
#[derive(Debug)]
pub enum Refused {
    /// 404: no such library, plugin or version.
    NotFound(String),
    /// A status with a sentence for the person.
    Rule(u16, String),
    /// A status with both a machine-readable error code and a localized sentence.
    Coded(u16, &'static str, String),
    /// The connection was not made: as the credential form answers it.
    Connection(Box<steve_modules::vault::VaultError>),
}

impl Refused {
    fn rule(msg: impl Into<String>) -> Self {
        Refused::Rule(400, msg.into())
    }
    fn conflict(msg: impl Into<String>) -> Self {
        Refused::Rule(409, msg.into())
    }
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Refused::NotFound(m) | Refused::Rule(_, m) | Refused::Coded(_, _, m) => anyhow!("{m}"),
            Refused::Connection(e) => anyhow!("{e}"),
        }
    }
}

impl From<StoresFileError> for Refused {
    fn from(err: StoresFileError) -> Self {
        match err {
            StoresFileError::InvalidList { .. } => Refused::Coded(
                409,
                STORE_LIST_INVALID_CODE,
                steve_i18n::t!("hub.plugins.library_list_invalid"),
            ),
            StoresFileError::Io(_) => {
                Refused::Rule(500, steve_i18n::t!("hub.plugins.library_list_read_failed"))
            }
        }
    }
}

impl From<anyhow::Error> for Refused {
    fn from(e: anyhow::Error) -> Self {
        Refused::Rule(400, format!("{e:#}"))
    }
}

impl From<std::io::Error> for Refused {
    fn from(e: std::io::Error) -> Self {
        Refused::Rule(500, e.to_string())
    }
}

/// Initial buffer capacity for in-memory serialized plugin config JSON so typical configs do not
/// reallocate intermediate unzeroized heap fragments.
const INITIAL_SECRET_JSON_CAPACITY: usize = 4096;

#[derive(Clone, PartialEq, Eq)]
struct SecretRef {
    instance_id: String,
    /// Workspace owning the connection (matched by `on_disconnect`).
    conn_ws: String,
    /// Workspace owning the Vault credential item.
    ws: String,
    me: String,
    item_id: String,
}

/// Per-store monotonic sync generation state guarded strictly by [`Inner::change`].
/// Prevents an earlier out-of-lock `sync_one` fetch from overwriting a newer committed sync or
/// store lifecycle mutation (`add_store`, `remove_store`, `reset_stores`).
#[derive(Default)]
struct StoreSyncEpochs {
    next_seq: u64,
    reset_seq: u64,
    last_committed: HashMap<String, u64>,
}

impl StoreSyncEpochs {
    fn next(&mut self) -> u64 {
        self.next_seq = self
            .next_seq
            .checked_add(1)
            .expect("store sync sequence overflow");
        self.next_seq
    }

    fn record_commit(&mut self, store_id: &str, seq: u64) {
        let entry = self.last_committed.entry(store_id.to_owned()).or_insert(0);
        if seq > *entry {
            *entry = seq;
        }
    }

    fn advance(&mut self, store_id: &str) {
        let seq = self.next();
        self.last_committed.insert(store_id.to_owned(), seq);
    }

    fn advance_all(&mut self) {
        self.reset_seq = self.next();
        self.last_committed.clear();
    }

    fn is_stale(&self, store_id: &str, seq: u64) -> bool {
        seq <= self.reset_seq
            || self
                .last_committed
                .get(store_id)
                .is_some_and(|&committed| committed >= seq)
    }
}

struct Inner {
    home: PathBuf,
    dir: PathBuf,
    http: install::HttpPool,
    target: String,
    hub_version: Option<semver::Version>,
    /// The first library of an installation whose list was never changed.
    first: Option<String>,
    auto_sync: AtomicBool,
    upgrade_ready_within: Duration,
    companion_ready_within: Duration,
    /// One lifecycle mutation (`reconcile`, `install`, `rollback`, `uninstall`, `configure_companion`,
    /// `connect`, or `stores.json` write) at a time. Network store sync fetches and periodic
    /// reconcile companion readiness probes run OUTSIDE this lock. Also protects per-store sync
    /// epochs against out-of-order writebacks.
    change: tokio::sync::Mutex<StoreSyncEpochs>,
    /// Monotonic generation counter for [`Self::companion_endpoints`] so a stopping supervisor's
    /// `on_stop` hook can never clear or unlink a newer supervisor's endpoint/socket.
    companion_endpoint_gen: AtomicU64,
    /// Live companion daemon endpoints keyed by runner id `(generation, endpoint)` (ephemeral HTTP
    /// ports are kept strictly in memory here and never persisted to `daemon.json`).
    companion_endpoints: RwLock<HashMap<String, (u64, RuntimeEndpoint)>>,
    /// Monotonic generation counter for [`Self::plugin_sockets`] so a stopping plugin supervisor's
    /// `on_stop` hook can never unlink a newer supervisor's active Unix socket.
    plugin_socket_gen: AtomicU64,
    /// Live `channel.v2` plugin Unix socket paths keyed by instance id `(generation, path)`.
    plugin_sockets: RwLock<HashMap<String, (u64, PathBuf)>>,
    /// Last `STEVE_PLUGIN_COMPANION_ENDPOINT` value injected into each running plugin instance so
    /// `reconcile` restarts dependent plugins whenever an HTTP companion crash-restarts onto a new
    /// ephemeral port.
    instance_companion_endpoints: RwLock<HashMap<String, String>>,
    runner: Runner,
    store: steve_store::Store,
    vault: steve_modules::vault::Vault,
    /// In-memory index from `connection_id` to plugin instance Vault secret references so
    /// [`Plugins::usage_hook`]'s `on_disconnect` destroys Vault secrets inside the SQLite write
    /// transaction without scanning `instances/` on disk.
    conn_secrets: std::sync::RwLock<BTreeMap<String, Vec<SecretRef>>>,
    /// Structured owned-process registry directory (`<data_dir>/owned-procs`) for HealthWatch.
    owned_procs_dir: RwLock<Option<PathBuf>>,
    /// Latest snapshot of non-v2 leftovers under `plugins/installed/` and `plugins/instances/`,
    /// populated on startup and refreshed on `list()` and `remove_leftover()`.
    detected_leftovers: std::sync::RwLock<Vec<PluginLeftover>>,
}

#[derive(Clone)]
pub struct Plugins(Arc<Inner>);

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path.parent().unwrap_or(Path::new("."));
    run::ensure_private_dir(parent)?;
    let tmp = parent.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut f = o.open(&tmp)?;
    let res = (|| -> std::io::Result<()> {
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn write_json<T: Serialize>(path: &Path, v: &T) -> std::io::Result<()> {
    write_private(path, &serde_json::to_vec_pretty(v)?)
}

fn read_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    std::fs::read(path)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(serde_json::from_slice(
        &read_bytes(path).with_context(|| path.display().to_string())?,
    )?)
}

fn remove_dir_tree(path: &Path) -> std::io::Result<()> {
    std::fs::remove_dir_all(path)
}

fn subdirs(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.'))
        .collect();
    out.sort();
    out
}

/// Removes unpacked version directories other than `keep_a` (current) and optional `keep_b` (previous).
fn prune_versions(dir: &Path, keep_a: &str, keep_b: Option<&str>) {
    for old in subdirs(dir) {
        if old != keep_a && keep_b != Some(old.as_str()) {
            let _ = remove_dir_tree(&dir.join(old));
        }
    }
}

/// Strips `?query` and `#fragment` components from any `http://` / `https://` URLs embedded in
/// transport error strings so pre-signed download query strings are never persisted to `stores.json`
/// or the plugin audit table.
fn strip_url_queries(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest
        .find("https://")
        .into_iter()
        .chain(rest.find("http://"))
        .min()
    {
        out.push_str(&rest[..pos]);
        let url_part = &rest[pos..];
        let end = url_part
            .find(|c: char| {
                c.is_whitespace() || matches!(c, ')' | ']' | '}' | '"' | '\'' | '<' | '>' | ',')
            })
            .unwrap_or(url_part.len());
        let token = &url_part[..end];
        let cut = token.find(['?', '#']).unwrap_or(token.len());
        out.push_str(&token[..cut]);
        rest = &url_part[end..];
    }
    out.push_str(rest);
    out
}

/// Removes a directory tree if present, ignoring `NotFound` and propagating real I/O errors.
fn remove_dir_if_exists(path: &Path) -> std::io::Result<()> {
    match remove_dir_tree(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn record_lifecycle_metric(plugin: &str, op: &'static str, result: &'static str) {
    metrics::counter!(
        "steve_plugin_lifecycle_total",
        "plugin" => plugin.to_owned(),
        "op" => op,
        "result" => result
    )
    .increment(1);
}

fn unsupported_plugin_error(reason: &str) -> Refused {
    match reason {
        "protocol_retired" => Refused::rule(steve_i18n::t!("hub.plugins.protocol_retired")),
        "kind" => Refused::rule(steve_i18n::t!("hub.plugins.unsupported_kind")),
        _ => Refused::rule(steve_i18n::t!("hub.plugins.needs_newer")),
    }
}

impl Plugins {
    /// `home` is `STEVE_HOME`; `first` the library a new installation starts with
    /// ([`LIBRARY_VAR`], else [`OFFICIAL_LIBRARY`]).
    pub fn new(
        home: &Path,
        first: Option<String>,
        store: steve_store::Store,
        vault: steve_modules::vault::Vault,
    ) -> Result<Plugins> {
        Self::new_with_runner(home, first, store, vault, Runner::default())
    }

    fn new_with_runner(
        home: &Path,
        first: Option<String>,
        store: steve_store::Store,
        vault: steve_modules::vault::Vault,
        runner: Runner,
    ) -> Result<Plugins> {
        Self::new_with_runner_and_companion_ready_within(
            home,
            first,
            store,
            vault,
            runner,
            companion::COMPANION_READY_WITHIN,
        )
    }

    #[cfg(test)]
    fn new_with_hub_version(
        home: &Path,
        first: Option<String>,
        store: steve_store::Store,
        vault: steve_modules::vault::Vault,
        hub_version: Option<semver::Version>,
    ) -> Result<Plugins> {
        Self::new_with_opts(
            home,
            first,
            store,
            vault,
            Runner::default(),
            companion::COMPANION_READY_WITHIN,
            hub_version,
        )
    }

    fn new_with_runner_and_companion_ready_within(
        home: &Path,
        first: Option<String>,
        store: steve_store::Store,
        vault: steve_modules::vault::Vault,
        runner: Runner,
        companion_ready_within: Duration,
    ) -> Result<Plugins> {
        let hub_version =
            option_env!("STEVE_BUILD_VERSION").and_then(|v| semver::Version::parse(v).ok());
        Self::new_with_opts(
            home,
            first,
            store,
            vault,
            runner,
            companion_ready_within,
            hub_version,
        )
    }

    fn new_with_opts(
        home: &Path,
        first: Option<String>,
        store: steve_store::Store,
        vault: steve_modules::vault::Vault,
        runner: Runner,
        companion_ready_within: Duration,
        hub_version: Option<semver::Version>,
    ) -> Result<Plugins> {
        let home = crate::config::resolve(home);
        let first = match first.as_deref().map(str::trim) {
            Some("off") | Some("") => None,
            Some(a) => Some(a.to_string()),
            None => Some(OFFICIAL_LIBRARY.to_string()),
        };
        let plugins = Plugins(Arc::new(Inner {
            dir: home.join("plugins"),
            home,
            http: install::HttpPool::new()?,
            target: env!("STEVE_BUILD_TARGET").to_string(),
            hub_version,
            first,
            auto_sync: AtomicBool::new(true),
            upgrade_ready_within: UPGRADE_READY_WITHIN,
            companion_ready_within,
            change: tokio::sync::Mutex::new(StoreSyncEpochs::default()),
            companion_endpoint_gen: AtomicU64::new(1),
            companion_endpoints: RwLock::new(HashMap::new()),
            plugin_socket_gen: AtomicU64::new(1),
            plugin_sockets: RwLock::new(HashMap::new()),
            instance_companion_endpoints: RwLock::new(HashMap::new()),
            runner,
            store,
            vault,
            conn_secrets: std::sync::RwLock::new(BTreeMap::new()),
            owned_procs_dir: RwLock::new(None),
            detected_leftovers: std::sync::RwLock::new(Vec::new()),
        }));
        for inst in plugins.instances() {
            plugins.record_instance_secret(&inst);
        }
        plugins.refresh_leftovers(true);
        Ok(plugins)
    }

    fn record_instance_secret(&self, inst: &Instance) {
        let Some(conn_id) = inst.connection.as_deref() else {
            return;
        };
        let mut entries = vec![SecretRef {
            instance_id: inst.id.clone(),
            conn_ws: inst.ws.clone(),
            ws: inst.ws.clone(),
            me: inst.me.clone(),
            item_id: inst.secret_item.clone(),
        }];
        if let Some(comp) = self.companion_state(&self.instance_companion_dir(&inst.id))
            && let Some(item_id) = comp.secret_item
        {
            entries.push(SecretRef {
                instance_id: inst.id.clone(),
                conn_ws: inst.ws.clone(),
                ws: comp.ws,
                me: comp.me,
                item_id,
            });
        }
        let mut map = self
            .0
            .conn_secrets
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let list = map.entry(conn_id.to_owned()).or_default();
        list.retain(|r| r.instance_id != inst.id);
        list.extend(entries);
    }

    fn forget_instance_secret(&self, instance_id: &str) {
        let mut map = self
            .0
            .conn_secrets
            .write()
            .unwrap_or_else(|e| e.into_inner());
        map.retain(|_, list| {
            list.retain(|r| r.instance_id != instance_id);
            !list.is_empty()
        });
    }

    fn conn_secrets_for(&self, ws: &str, connection_id: &str) -> Vec<SecretRef> {
        self.0
            .conn_secrets
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(connection_id)
            .map(|list| list.iter().filter(|r| r.conn_ws == ws).cloned().collect())
            .unwrap_or_default()
    }

    fn has_conn_secret_for_instance(&self, instance_id: &str) -> bool {
        self.0
            .conn_secrets
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|list| list.iter().any(|r| r.instance_id == instance_id))
    }

    fn is_instance_active(&self, id: &str) -> bool {
        let comp_id = companion::instance_runner_id(id);
        !matches!(self.status(id), Status::Stopped)
            || !matches!(self.status(&comp_id), Status::Stopped)
            || self.has_conn_secret_for_instance(id)
    }

    fn is_install_active(&self, store: &str, plugin: &str) -> bool {
        let shared_id = companion::shared_runner_id(store, plugin);
        !matches!(self.status(&shared_id), Status::Stopped)
            || self
                .instances()
                .iter()
                .any(|i| i.store == store && i.plugin == plugin)
    }

    pub fn set_auto_sync(&self, enabled: bool) {
        self.0.auto_sync.store(enabled, Ordering::Relaxed);
    }

    pub fn hub_version(&self) -> Option<&semver::Version> {
        self.0.hub_version.as_ref()
    }

    async fn audit(&self, ws: &str, actor: &str, event: audit::PluginAuditEvent) {
        audit::record(&self.0.store, ws, actor, event).await;
    }

    fn instance(&self, id: &str) -> Option<Instance> {
        read_json(&self.instance_dir(id).join("instance.json")).ok()
    }

    /// The target this Hub installs artifacts for.
    pub fn target(&self) -> &str {
        &self.0.target
    }

    pub fn set_owned_procs_dir(&self, dir: PathBuf) {
        *self
            .0
            .owned_procs_dir
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(dir);
    }

    fn owned_procs_dir(&self) -> Option<PathBuf> {
        self.0
            .owned_procs_dir
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn stores_file(&self) -> PathBuf {
        self.0.dir.join("stores.json")
    }

    fn lock_file(&self) -> PathBuf {
        self.0.dir.join("installed.lock.json")
    }

    fn plugin_dir(&self, store: &str, plugin: &str) -> PathBuf {
        self.0.dir.join("installed").join(store).join(plugin)
    }

    fn instance_dir(&self, id: &str) -> PathBuf {
        self.0.dir.join("instances").join(id)
    }

    fn daemon_dir(&self, store: &str, plugin: &str) -> PathBuf {
        self.0.dir.join("daemons").join(store).join(plugin)
    }

    fn instance_companion_dir(&self, id: &str) -> PathBuf {
        self.instance_dir(id).join("companion")
    }

    fn companion_state(&self, dir: &Path) -> Option<CompanionState> {
        read_json(&dir.join(companion::COMPANION_STATE_FILE)).ok()
    }

    fn set_companion_endpoint(&self, id: &str, ep: RuntimeEndpoint) -> u64 {
        let epoch = self.0.companion_endpoint_gen.fetch_add(1, Ordering::AcqRel);
        let mut map = self
            .0
            .companion_endpoints
            .write()
            .unwrap_or_else(|e| e.into_inner());
        map.insert(id.to_owned(), (epoch, ep));
        epoch
    }

    fn get_companion_endpoint(&self, id: &str) -> Option<RuntimeEndpoint> {
        self.0
            .companion_endpoints
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .map(|(_, ep)| ep.clone())
    }

    fn take_companion_endpoint(&self, id: &str) -> Option<RuntimeEndpoint> {
        self.0
            .companion_endpoints
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
            .map(|(_, ep)| ep)
    }

    fn take_companion_endpoint_if_gen(
        &self,
        id: &str,
        expected_gen: u64,
    ) -> Option<RuntimeEndpoint> {
        let mut map = self
            .0
            .companion_endpoints
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if map.get(id).is_some_and(|(g, _)| *g == expected_gen) {
            map.remove(id).map(|(_, ep)| ep)
        } else {
            None
        }
    }

    fn set_instance_companion_endpoint(&self, instance_id: &str, endpoint: Option<String>) {
        let mut map = self
            .0
            .instance_companion_endpoints
            .write()
            .unwrap_or_else(|e| e.into_inner());
        match endpoint {
            Some(ep) => {
                map.insert(instance_id.to_owned(), ep);
            }
            None => {
                map.remove(instance_id);
            }
        }
    }

    fn get_instance_companion_endpoint(&self, instance_id: &str) -> Option<String> {
        self.0
            .instance_companion_endpoints
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(instance_id)
            .cloned()
    }

    fn companion_endpoint_url_for(&self, state: &CompanionState) -> Option<String> {
        if let Some(ep) = self.get_companion_endpoint(&state.id) {
            return Some(ep.endpoint_url());
        }
        if state.socket.is_some() && !state.listen.is_empty() {
            return Some(format!("unix://{}", state.listen));
        }
        None
    }

    fn write_private_in_tree<T: Serialize>(
        &self,
        root_subdir: &str,
        path: &Path,
        v: &T,
    ) -> std::io::Result<()> {
        let root = self.0.dir.join(root_subdir);
        let parent = path.parent().unwrap_or(&root);
        run::ensure_private_tree(&root, parent)?;
        write_json(path, v)
    }

    fn shared_companion_state(&self, store: &str, plugin: &str) -> Option<CompanionState> {
        self.companion_state(&self.daemon_dir(store, plugin))
    }

    fn shared_daemons(&self) -> Vec<CompanionState> {
        let root = self.0.dir.join("daemons");
        let mut out = Vec::new();
        for store in subdirs(&root) {
            for plugin in subdirs(&root.join(&store)) {
                if let Some(st) = self.shared_companion_state(&store, &plugin) {
                    out.push(st);
                }
            }
        }
        out
    }

    /// Reads `installed.lock.json` when present (returns `Ok(None)` if not created yet).
    pub fn lockfile(&self) -> Result<Option<InstalledLock>> {
        match read_json::<InstalledLock>(&self.lock_file()) {
            Ok(lock) => Ok(Some(lock)),
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Rewrites `installed.lock.json` atomically from the currently installed plugins while
    /// retaining any unhydrated lockfile entries (e.g. during staged recovery after a restore),
    /// unless explicitly removed by `uninstall`.
    fn write_lockfile(&self) -> std::io::Result<()> {
        self.write_lockfile_without(None)
    }

    fn write_lockfile_without(&self, removed: Option<(&str, &str)>) -> std::io::Result<()> {
        let mut by_key: BTreeMap<(String, String), LockedPlugin> = BTreeMap::new();
        for store in subdirs(&self.0.dir.join("installed")) {
            for inst in self.installed_in(&store) {
                let id = inst.current.plugin.id.clone();
                by_key.insert(
                    (store.clone(), id.clone()),
                    LockedPlugin {
                        store: store.clone(),
                        id,
                        kind: inst.current.plugin.kind,
                        current_version: inst.current.version.version,
                        current_sha256: inst.current.sha256,
                        previous_version: inst.previous.as_ref().map(|p| p.version.version.clone()),
                        previous_sha256: inst.previous.as_ref().map(|p| p.sha256.clone()),
                        installed: inst.current.installed,
                    },
                );
            }
        }
        if let Ok(Some(existing)) = self.lockfile() {
            for lp in existing.plugins {
                if removed == Some((lp.store.as_str(), lp.id.as_str())) {
                    continue;
                }
                by_key
                    .entry((lp.store.clone(), lp.id.clone()))
                    .or_insert(lp);
            }
        }
        let locked: Vec<LockedPlugin> = by_key.into_values().collect();
        write_json(
            &self.lock_file(),
            &InstalledLock {
                format: LOCKFILE_FORMAT,
                plugins: locked,
            },
        )
    }

    fn missing_locked_plugins(&self) -> Vec<LockedPlugin> {
        let Ok(Some(lock)) = self.lockfile() else {
            return Vec::new();
        };
        lock.plugins
            .into_iter()
            .filter(|lp| self.installed(&lp.store, &lp.id).is_none())
            .collect()
    }

    /// Strictly parses the library list from `stores.json` while discarding any stale/invalid
    /// disposable cached v2 index (logging path diagnostics server-side only). Always read-only.
    fn load_stores(&self) -> std::result::Result<Vec<StoreRec>, StoresFileError> {
        let file = self.stores_file();
        match read_bytes(&file) {
            Ok(bytes) => {
                let res = parse_stores_json_with_diagnostics(&bytes);
                match res {
                    Ok((stores, discarded)) => {
                        for d in discarded {
                            tracing::warn!(
                                store = %d.store_id,
                                error = %d.detail,
                                "discarded stale cached plugin library index; marked for refresh"
                            );
                            metrics::counter!(
                                "steve_plugin_store_cache_discarded_total",
                                "reason" => "stale_index_cache"
                            )
                            .increment(1);
                        }
                        return Ok(stores);
                    }
                    Err(StoresFileError::InvalidList { detail }) => {
                        tracing::error!(
                            path = %file.display(),
                            error = %detail,
                            "plugin library list failed strict parsing"
                        );
                        metrics::counter!("steve_plugin_store_list_invalid_total").increment(1);
                        return Err(StoresFileError::InvalidList { detail });
                    }
                    Err(e @ StoresFileError::Io(_)) => return Err(e),
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::error!(
                    path = %file.display(),
                    error = %e,
                    "failed to read plugin library file"
                );
                return Err(StoresFileError::Io(e));
            }
        }
        Ok(self
            .0
            .first
            .as_deref()
            .and_then(|a| Address::parse(a).ok())
            .map(|a| StoreRec {
                id: a.slug(),
                address: a.display(),
                added: 0,
                checked: None,
                error: None,
                error_code: None,
                needs_refresh: true,
                etag: None,
                private: false,
                auth_item: None,
                auth_ws: None,
                index: None,
            })
            .into_iter()
            .collect())
    }

    /// The libraries: the stored list (with disposable stale cached indexes discarded and marked
    /// for refresh), or the first library of an installation that never changed it.
    pub fn stores(&self) -> Result<Vec<StoreRec>> {
        self.load_stores().map_err(anyhow::Error::from)
    }

    fn store(&self, id: &str) -> Result<StoreRec, Refused> {
        self.load_stores()?
            .into_iter()
            .find(|s| s.id == id)
            .ok_or_else(|| Refused::NotFound(steve_i18n::t!("hub.plugins.no_library")))
    }

    async fn store_bearer(&self, rec: &StoreRec) -> Result<Option<Zeroizing<String>>, Refused> {
        let (Some(item_id), Some(ws)) = (rec.auth_item.clone(), rec.auth_ws.clone()) else {
            return Ok(None);
        };
        let vault = self.0.vault.clone();
        let store_id = rec.id.clone();
        let token = tokio::task::spawn_blocking(move || {
            vault.with_credential(
                &ws,
                &item_id,
                &format!("store:{store_id}"),
                STORE_AUTH_SECRET_PURPOSE,
                |cred| {
                    cred.text(VAULT_STORE_TOKEN_KEY)
                        .map(|s| Zeroizing::new(s.to_owned()))
                },
            )
        })
        .await
        .map_err(|e| Refused::Rule(500, format!("vault task failed: {e}")))?
        .map_err(|e| Refused::Connection(Box::new(e)))?;
        let Some(token) = token else {
            return Err(Refused::Rule(
                500,
                format!("store {} vault auth item is missing token", rec.id),
            ));
        };
        Ok(Some(token))
    }

    async fn fetch_index(
        &self,
        address: &Address,
        bearer: Option<&str>,
        etag: Option<&str>,
    ) -> Result<Option<(Index, Option<String>)>> {
        match install::read_index(&self.0.http, address, bearer, etag).await? {
            FetchedIndex::NotModified => Ok(None),
            FetchedIndex::Body { bytes, etag } => Ok(Some((index::parse(&bytes)?, etag))),
        }
    }

    /// Adds a library: its v2 index is read first (without holding `change` across network I/O),
    /// and an address without a readable index is not added. For private HTTPS/GitHub libraries,
    /// `auth_token` is stored encrypted in the system Vault and never written to `stores.json`.
    pub async fn add_store(
        &self,
        who: &Caller,
        input: &str,
        auth_token: Option<Zeroizing<String>>,
    ) -> Result<StoreRec, Refused> {
        let address = Address::parse(input)?;
        let auth_token = match auth_token {
            Some(tok) => {
                let trimmed = tok.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    if trimmed.len() > MAX_AUTH_TOKEN_BYTES || trimmed.chars().any(char::is_control)
                    {
                        return Err(Refused::rule("invalid library auth token"));
                    }
                    if !address.supports_bearer_auth() {
                        return Err(Refused::rule(steve_i18n::t!(
                            "hub.plugins.auth_token_https"
                        )));
                    }
                    Some(Zeroizing::new(trimmed.to_owned()))
                }
            }
            None => None,
        };
        // Pre-check duplicates & capacity under a brief lock, then release before network fetch.
        {
            let _g = self.0.change.lock().await;
            let stores = self.load_stores()?;
            if stores.iter().any(|s| s.address == address.display()) {
                return Err(Refused::conflict(steve_i18n::t!(
                    "hub.plugins.library_twice"
                )));
            }
            if stores.len() >= MAX_STORES {
                return Err(Refused::rule(steve_i18n::t!(
                    "hub.plugins.too_many_libraries"
                )));
            }
        }
        let Some((index, etag)) = self
            .fetch_index(&address, auth_token.as_deref().map(String::as_str), None)
            .await
            .map_err(|e| Refused::rule(strip_url_queries(&format!("{e:#}"))))?
        else {
            return Err(Refused::rule("unexpected 304 when adding library"));
        };
        let mut g = self.0.change.lock().await;
        let mut stores = self.load_stores()?;
        if stores.iter().any(|s| s.address == address.display()) {
            return Err(Refused::conflict(steve_i18n::t!(
                "hub.plugins.library_twice"
            )));
        }
        if stores.len() >= MAX_STORES {
            return Err(Refused::rule(steve_i18n::t!(
                "hub.plugins.too_many_libraries"
            )));
        }
        let slug = address.slug();
        let mut id = slug.clone();
        let mut n = 2;
        while stores.iter().any(|s| s.id == id) || self.0.dir.join("installed").join(&id).exists() {
            id = format!("{slug}-{n}");
            n += 1;
        }
        let (private, auth_item, auth_ws) = if let Some(tok) = auth_token {
            let vault = self.0.vault.clone();
            let ws = who.ws.clone();
            let me = who.me.clone();
            let title = format!("{STORE_VAULT_TITLE_PREFIX}{id}");
            let item_id = tokio::task::spawn_blocking(move || {
                vault.create_credential(
                    &ws,
                    &me,
                    &title,
                    None,
                    vec![(VAULT_STORE_TOKEN_KEY.to_string(), tok)],
                )
            })
            .await
            .map_err(|e| Refused::Rule(500, format!("vault task failed: {e}")))?
            .map_err(|e| Refused::Connection(Box::new(e)))?;
            (true, Some(item_id), Some(who.ws.clone()))
        } else {
            (false, None, None)
        };
        let rec = StoreRec {
            id,
            address: address.display(),
            added: now(),
            checked: Some(now()),
            error: None,
            error_code: None,
            needs_refresh: false,
            etag,
            private,
            auth_item: auth_item.clone(),
            auth_ws: auth_ws.clone(),
            index: Some(index),
        };
        stores.push(rec.clone());
        if let Err(e) = write_json(&self.stores_file(), &stores) {
            if let Some(item_id) = auth_item.as_deref()
                && let Err(de) = self.destroy_secret_item(&who.ws, &who.me, item_id).await
            {
                tracing::error!(
                    store = %rec.id,
                    item = %item_id,
                    "private library vault token orphaned after stores.json write failure: {de:#}"
                );
            }
            return Err(e.into());
        }
        g.advance(&rec.id);
        drop(g);
        self.audit(
            &who.ws,
            &who.me,
            audit::PluginAuditEvent::StoreAdd(audit::StoreAddDetail {
                store: rec.id.clone(),
                address: rec.address.clone(),
                plugins: rec.index.as_ref().map_or(0, |i| i.plugins.len()),
            }),
        )
        .await;
        Ok(rec)
    }

    /// Reads one library's index without holding `self.0.change` across network I/O, then briefly
    /// acquires `self.0.change` to merge the result into `stores.json`.
    async fn sync_one(
        &self,
        id: &str,
        respect_test_guard: bool,
    ) -> Result<Option<StoreRec>, Refused> {
        // Phase 1: snapshot store metadata and allocate a monotonic sync generation under a brief lock.
        let (snapshot, sync_seq) = {
            let mut g = self.0.change.lock().await;
            let stores = self.load_stores()?;
            let snapshot = stores
                .into_iter()
                .find(|s| s.id == id)
                .ok_or_else(|| Refused::NotFound(steve_i18n::t!("hub.plugins.no_library")))?;
            let sync_seq = g.next();
            (snapshot, sync_seq)
        };
        let address = Address::parse(&snapshot.address)?;
        if respect_test_guard
            && let index::Location::Url(u) = address.index_location()
            && steve_modules::net::check_url(&u).is_err()
        {
            return Ok(None);
        }
        // Phase 2: fetch bearer token and HTTP index with ZERO `change` lock held.
        // Only send ETag when a valid cached v2 index actually exists so a 304 never leaves a
        // library without an index after discarding a stale cache.
        let etag_for_fetch = snapshot.index.as_ref().and(snapshot.etag.as_deref());
        let bearer = self.store_bearer(&snapshot).await?;
        let started = Instant::now();
        let outcome = self
            .fetch_index(
                &address,
                bearer.as_deref().map(String::as_str),
                etag_for_fetch,
            )
            .await;
        let elapsed = started.elapsed().as_secs_f64();
        let sync_result = match &outcome {
            Ok(Some(_)) => "ok",
            Ok(None) => "not_modified",
            Err(_) => "error",
        };
        metrics::counter!(
            "steve_plugin_store_sync_total",
            "store" => snapshot.id.clone(),
            "result" => sync_result
        )
        .increment(1);
        metrics::histogram!(
            "steve_plugin_store_sync_seconds",
            "store" => snapshot.id.clone()
        )
        .record(elapsed);

        // Phase 3: commit result atomically under a brief lock, verifying BOTH exact store
        // identity (preventing clobbering across remove/re-add) AND per-store sync generation
        // (preventing a slow out-of-lock sync from overwriting a newer completed refresh/mutation).
        let mut g = self.0.change.lock().await;
        let mut stores = self.load_stores()?;
        let Some(rec) = stores.iter_mut().find(|s| {
            s.id == id
                && s.address == snapshot.address
                && s.added == snapshot.added
                && s.auth_item == snapshot.auth_item
        }) else {
            return Ok(None);
        };
        if g.is_stale(id, sync_seq) {
            tracing::debug!(
                store = %id,
                sync_seq,
                "discarded superseded plugin store sync result"
            );
            return Ok(Some(rec.clone()));
        }
        match outcome {
            Ok(Some((index, etag))) => {
                rec.index = Some(index);
                rec.etag = etag;
                rec.checked = Some(now());
                rec.error = None;
                rec.error_code = None;
                rec.needs_refresh = false;
            }
            Ok(None) => {
                rec.checked = Some(now());
                rec.error = None;
                rec.error_code = None;
                rec.needs_refresh = rec.index.is_none();
            }
            Err(e) => {
                rec.error = Some(strip_url_queries(&format!("{e:#}")));
                rec.error_code = None;
                rec.needs_refresh = rec.index.is_none();
            }
        }
        let out = rec.clone();
        write_json(&self.stores_file(), &stores)?;
        g.record_commit(id, sync_seq);
        Ok(Some(out))
    }

    /// Reads a library's index again (manual owner action; audited). A failed read is recorded on
    /// the library and the index it had stays, so what is installed keeps its description.
    pub async fn refresh(&self, who: &Caller, id: &str) -> Result<StoreRec, Refused> {
        let out = self
            .sync_one(id, false)
            .await?
            .ok_or_else(|| Refused::NotFound(steve_i18n::t!("hub.plugins.no_library")))?;
        self.audit(
            &who.ws,
            &who.me,
            audit::PluginAuditEvent::StoreRefresh(audit::StoreRefreshDetail {
                store: out.id.clone(),
                ok: out.error.is_none(),
                plugins: out.index.as_ref().map_or(0, |i| i.plugins.len()),
                error: out.error.as_deref().map(audit::bound_error),
            }),
        )
        .await;
        Ok(out)
    }

    /// Background library sync (startup unread sync and 6-hour ETag refresh). Skips external URLs
    /// when outbound real-host guard is active, never holds `change` across network fetches, and
    /// does not write noisy manual-refresh audit rows.
    pub async fn sync_stores(&self, only_unread: bool) {
        let targets: Vec<(String, bool)> = match self.load_stores() {
            Ok(list) => list
                .into_iter()
                .map(|s| (s.id, s.checked.is_some() && !s.needs_refresh))
                .collect(),
            Err(e) => {
                tracing::warn!("plugin stores not read for auto-sync: {e:#}");
                return;
            }
        };
        for (id, fresh) in targets {
            if only_unread && fresh {
                continue;
            }
            if let Err(e) = self.sync_one(&id, true).await {
                tracing::debug!(store = %id, "plugin store auto-sync skipped/failed: {e:?}");
            }
        }
    }

    /// Owner-only recovery for a corrupted or structurally invalid `stores.json` library list:
    /// refuses with 409 if `stores.json` is absent (valid default state) or the stored list is
    /// already valid (so installed-library guards and Vault token cleanup on normal removal cannot
    /// be bypassed), removes an unreadable/invalid `stores.json`, advances sync epochs, and audits
    /// the reset.
    pub async fn reset_stores(&self, who: &Caller) -> Result<(), Refused> {
        let mut g = self.0.change.lock().await;
        let file = self.stores_file();
        let bytes = match read_bytes(&file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Refused::conflict(steve_i18n::t!(
                    "hub.plugins.library_list_valid"
                )));
            }
            Err(e) => {
                tracing::error!(
                    path = %file.display(),
                    error = %e,
                    "failed to read plugin library file before reset"
                );
                return Err(StoresFileError::Io(e).into());
            }
        };
        let reason = match parse_stores_json(&bytes) {
            Ok(_) => {
                return Err(Refused::conflict(steve_i18n::t!(
                    "hub.plugins.library_list_valid"
                )));
            }
            Err(StoresFileError::InvalidList { detail }) => detail,
            Err(e @ StoresFileError::Io(_)) => return Err(e.into()),
        };
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Refused::conflict(steve_i18n::t!(
                    "hub.plugins.library_list_valid"
                )));
            }
            Err(e) => {
                tracing::error!(
                    path = %file.display(),
                    error = %e,
                    "failed to delete invalid plugin library file"
                );
                return Err(StoresFileError::Io(e).into());
            }
        }
        g.advance_all();
        drop(g);
        tracing::warn!(
            actor = %who.me,
            reason = %reason,
            "owner reset invalid plugin library list file"
        );
        self.audit(
            &who.ws,
            &who.me,
            audit::PluginAuditEvent::StoreReset(audit::StoreResetDetail {
                reason: audit::bound_error(&reason),
            }),
        )
        .await;
        Ok(())
    }

    /// Removes a library nothing is installed from, destroying any private Vault auth token BEFORE
    /// removing the library record from `stores.json` so a Vault failure never orphans a PAT.
    pub async fn remove_store(&self, who: &Caller, id: &str) -> Result<(), Refused> {
        self.remove_store_with(who, id, |ws, actor, item| async move {
            self.destroy_secret_item(&ws, &actor, &item).await
        })
        .await
    }

    async fn remove_store_with<F, Fut>(
        &self,
        who: &Caller,
        id: &str,
        destroy: F,
    ) -> Result<(), Refused>
    where
        F: FnOnce(String, String, String) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let mut g = self.0.change.lock().await;
        let mut stores = self.load_stores()?;
        let Some(removed) = stores.iter().find(|s| s.id == id).cloned() else {
            return Err(Refused::NotFound(steve_i18n::t!("hub.plugins.no_library")));
        };
        if !self.installed_in(id).is_empty() {
            return Err(Refused::conflict(steve_i18n::t!(
                "hub.plugins.library_in_use"
            )));
        }
        if let (Some(item_id), Some(ws)) = (removed.auth_item.clone(), removed.auth_ws.clone()) {
            destroy(ws, who.me.clone(), item_id)
                .await
                .map_err(|e| Refused::Rule(500, format!("{e:#}")))?;
        }
        stores.retain(|s| s.id != id);
        write_json(&self.stores_file(), &stores)?;
        g.advance(id);
        drop(g);
        self.audit(
            &who.ws,
            &who.me,
            audit::PluginAuditEvent::StoreRemove(audit::StoreRemoveDetail {
                store: removed.id,
                address: removed.address,
            }),
        )
        .await;
        Ok(())
    }

    pub fn installed(&self, store: &str, plugin: &str) -> Option<Installed> {
        if !index::id_ok(store) || !index::id_ok(plugin) {
            return None;
        }
        read_json(&self.plugin_dir(store, plugin).join("installed.json")).ok()
    }

    fn installed_in(&self, store: &str) -> Vec<Installed> {
        subdirs(&self.0.dir.join("installed").join(store))
            .iter()
            .filter_map(|p| self.installed(store, p))
            .collect()
    }

    /// Returns the most recently cached leftover snapshot (initialized during startup).
    pub fn cached_leftovers(&self) -> Vec<PluginLeftover> {
        self.0
            .detected_leftovers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn classify_install_entry(&self, store: &str, plugin: &str) -> EntryProbe {
        self.classify_install_entry_with_active(
            store,
            plugin,
            self.is_install_active(store, plugin),
        )
    }

    fn classify_install_entry_with_active(
        &self,
        store: &str,
        plugin: &str,
        active: bool,
    ) -> EntryProbe {
        let dir = self.plugin_dir(store, plugin);
        let key = format!("{store}/{plugin}");
        let make =
            |reason: LeftoverReason, io_kind: Option<std::io::ErrorKind>| EntryProbe::Leftover {
                entry: PluginLeftover {
                    kind: LeftoverKind::Install,
                    key: key.clone(),
                    store: Some(store.to_owned()),
                    plugin: Some(plugin.to_owned()),
                    id: None,
                    reason,
                    removable: reason.is_removable() && !active,
                },
                io_kind,
            };
        let meta = match std::fs::symlink_metadata(&dir) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return EntryProbe::Missing,
            Err(e) => return make(LeftoverReason::TemporarilyUnreadable, Some(e.kind())),
        };
        if meta.file_type().is_symlink() {
            return make(LeftoverReason::Unreadable, None);
        }
        if !meta.file_type().is_dir() {
            return EntryProbe::NotTracked;
        }
        if !index::id_ok(store) || !index::id_ok(plugin) {
            return make(LeftoverReason::InvalidId, None);
        }
        match probe_v2_manifest::<Installed>(&dir.join("installed.json")) {
            Ok(()) => EntryProbe::ValidV2,
            Err((reason, io_kind)) => make(reason, io_kind),
        }
    }

    fn classify_instance_entry(&self, id: &str) -> EntryProbe {
        let active = self.is_instance_active(id);
        let dir = self.instance_dir(id);
        let make =
            |reason: LeftoverReason, io_kind: Option<std::io::ErrorKind>| EntryProbe::Leftover {
                entry: PluginLeftover {
                    kind: LeftoverKind::Instance,
                    key: id.to_owned(),
                    store: None,
                    plugin: None,
                    id: Some(id.to_owned()),
                    reason,
                    removable: reason.is_removable() && !active,
                },
                io_kind,
            };
        let meta = match std::fs::symlink_metadata(&dir) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return EntryProbe::Missing,
            Err(e) => return make(LeftoverReason::TemporarilyUnreadable, Some(e.kind())),
        };
        if meta.file_type().is_symlink() {
            return make(LeftoverReason::Unreadable, None);
        }
        if !meta.file_type().is_dir() {
            return EntryProbe::NotTracked;
        }
        match probe_v2_manifest::<Instance>(&dir.join("instance.json")) {
            Ok(()) => EntryProbe::ValidV2,
            Err((reason, io_kind)) => make(reason, io_kind),
        }
    }

    /// Scans `plugins/installed/<store>/<plugin>` and `plugins/instances/<id>` with strict
    /// per-entry error isolation and an upper entry bound ([`MAX_LEFTOVER_SCAN_ENTRIES`]):
    /// a failure reading any single entry affects only that entry.
    fn scan_leftovers(&self) -> Vec<(PluginLeftover, Option<std::io::ErrorKind>)> {
        let mut out = Vec::new();
        let mut inspected: usize = 0;
        let mut truncated = false;
        let referenced_installs: Vec<(String, String)> = self
            .instances()
            .into_iter()
            .map(|i| (i.store, i.plugin))
            .collect();

        let installed_root = self.0.dir.join("installed");
        match std::fs::symlink_metadata(&installed_root) {
            Ok(m) if m.file_type().is_symlink() || !m.file_type().is_dir() => {
                tracing::warn!("plugins/installed is not a regular directory; skipping scan");
            }
            Ok(_) => match std::fs::read_dir(&installed_root) {
                Ok(store_entries) => {
                    'stores: for store_res in store_entries {
                        if inspected >= MAX_LEFTOVER_SCAN_ENTRIES {
                            truncated = true;
                            break 'stores;
                        }
                        let store_ent = match store_res {
                            Ok(e) => e,
                            Err(e) => {
                                inspected += 1;
                                tracing::warn!(
                                    error = %e,
                                    "failed reading entry under plugins/installed; continuing"
                                );
                                continue;
                            }
                        };
                        let Ok(store) = store_ent.file_name().into_string() else {
                            inspected += 1;
                            tracing::warn!(
                                "skipping non-UTF-8 directory name under plugins/installed"
                            );
                            continue;
                        };
                        if store.starts_with('.') {
                            continue;
                        }
                        inspected += 1;
                        if !safe_entry_name(&store) {
                            tracing::warn!(
                                "skipping unsafe directory name under plugins/installed"
                            );
                            continue;
                        }
                        let store_dir = installed_root.join(&store);
                        match std::fs::symlink_metadata(&store_dir) {
                            Ok(m) if m.file_type().is_symlink() || !m.file_type().is_dir() => {
                                tracing::warn!(
                                    store = %store,
                                    "skipping non-directory or symlink under plugins/installed"
                                );
                                continue;
                            }
                            Ok(_) => {}
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                            Err(e) => {
                                tracing::warn!(
                                    store = %store,
                                    error = %e,
                                    "could not stat store directory under plugins/installed; continuing"
                                );
                                continue;
                            }
                        }
                        let plugin_entries = match std::fs::read_dir(&store_dir) {
                            Ok(rd) => rd,
                            Err(e) => {
                                tracing::warn!(
                                    store = %store,
                                    error = %e,
                                    "could not read store directory under plugins/installed; continuing"
                                );
                                continue;
                            }
                        };
                        for plugin_res in plugin_entries {
                            if inspected >= MAX_LEFTOVER_SCAN_ENTRIES {
                                truncated = true;
                                break 'stores;
                            }
                            let plugin_ent = match plugin_res {
                                Ok(e) => e,
                                Err(e) => {
                                    inspected += 1;
                                    tracing::warn!(
                                        store = %store,
                                        error = %e,
                                        "failed reading plugin directory entry; continuing"
                                    );
                                    continue;
                                }
                            };
                            let Ok(plugin) = plugin_ent.file_name().into_string() else {
                                inspected += 1;
                                tracing::warn!(
                                    store = %store,
                                    "skipping non-UTF-8 plugin directory name"
                                );
                                continue;
                            };
                            if plugin.starts_with('.') {
                                continue;
                            }
                            inspected += 1;
                            if !safe_entry_name(&plugin) {
                                tracing::warn!(
                                    store = %store,
                                    "skipping unsafe plugin directory name"
                                );
                                continue;
                            }
                            let shared_id = companion::shared_runner_id(&store, &plugin);
                            let active = !matches!(self.status(&shared_id), Status::Stopped)
                                || referenced_installs
                                    .iter()
                                    .any(|(s, p)| s == &store && p == &plugin);
                            if let EntryProbe::Leftover { entry, io_kind } =
                                self.classify_install_entry_with_active(&store, &plugin, active)
                            {
                                out.push((entry, io_kind));
                            }
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::warn!(error = %e, "could not read plugins/installed; continuing");
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(error = %e, "could not stat plugins/installed; continuing");
            }
        }

        let instances_root = self.0.dir.join("instances");
        if !truncated {
            match std::fs::symlink_metadata(&instances_root) {
                Ok(m) if m.file_type().is_symlink() || !m.file_type().is_dir() => {
                    tracing::warn!("plugins/instances is not a regular directory; skipping scan");
                }
                Ok(_) => match std::fs::read_dir(&instances_root) {
                    Ok(entries) => {
                        for ent_res in entries {
                            if inspected >= MAX_LEFTOVER_SCAN_ENTRIES {
                                truncated = true;
                                break;
                            }
                            let ent = match ent_res {
                                Ok(e) => e,
                                Err(e) => {
                                    inspected += 1;
                                    tracing::warn!(
                                        error = %e,
                                        "failed reading entry under plugins/instances; continuing"
                                    );
                                    continue;
                                }
                            };
                            let Ok(id) = ent.file_name().into_string() else {
                                inspected += 1;
                                tracing::warn!(
                                    "skipping non-UTF-8 directory name under plugins/instances"
                                );
                                continue;
                            };
                            if id.starts_with('.') {
                                continue;
                            }
                            inspected += 1;
                            if !safe_entry_name(&id) {
                                tracing::warn!(
                                    "skipping unsafe directory name under plugins/instances"
                                );
                                continue;
                            }
                            if let EntryProbe::Leftover { entry, io_kind } =
                                self.classify_instance_entry(&id)
                            {
                                out.push((entry, io_kind));
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        tracing::warn!(error = %e, "could not read plugins/instances; continuing");
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::warn!(error = %e, "could not stat plugins/instances; continuing");
                }
            }
        }

        if truncated {
            tracing::warn!(
                limit = MAX_LEFTOVER_SCAN_ENTRIES,
                found = out.len(),
                "plugin leftover scan reached entry limit; remaining entries were skipped"
            );
        }

        out.sort_by(|(a, _), (b, _)| a.kind.cmp(&b.kind).then_with(|| a.key.cmp(&b.key)));
        out
    }

    fn refresh_leftovers(&self, log_startup: bool) -> Vec<PluginLeftover> {
        let scanned = self.scan_leftovers();
        if log_startup && !scanned.is_empty() {
            tracing::warn!(
                count = scanned.len(),
                "detected unsupported pre-v2 plugin leftovers; entries will not be started"
            );
            for (entry, io_kind) in scanned.iter().take(MAX_LEFTOVER_STARTUP_WARN_LOGS) {
                tracing::warn!(
                    kind = entry.kind.as_str(),
                    key = %entry.key,
                    reason = entry.reason.as_str(),
                    removable = entry.removable,
                    io_kind = ?io_kind,
                    "unsupported plugin leftover detected at startup"
                );
            }
            if scanned.len() > MAX_LEFTOVER_STARTUP_WARN_LOGS {
                tracing::warn!(
                    omitted = scanned.len() - MAX_LEFTOVER_STARTUP_WARN_LOGS,
                    limit = MAX_LEFTOVER_STARTUP_WARN_LOGS,
                    "additional unsupported plugin leftovers omitted from startup log"
                );
            }
        }
        let entries: Vec<PluginLeftover> = scanned.into_iter().map(|(e, _)| e).collect();
        metrics::gauge!("steve_plugin_leftovers").set(entries.len() as f64);
        *self
            .0
            .detected_leftovers
            .write()
            .unwrap_or_else(|e| e.into_inner()) = entries.clone();
        entries
    }

    /// Removes one unsupported non-v2 leftover install or instance entry.
    ///
    /// Under the lifecycle lock: checks ancestor directories for symlinks, refuses running or
    /// still-referenced entries with `409 Conflict`, re-verifies the target does not deserialize
    /// as v2 (`409 Conflict`), fails closed on transient manifest I/O errors (`503 Service
    /// Unavailable`), revokes exact-matched instance Vault credentials BEFORE deleting the
    /// directory, re-validates ancestor directories after the Vault `.await`, removes the entry
    /// without following symlinks, prunes an empty parent store directory for installs, and
    /// records a `plugin.leftover.remove` audit entry.
    pub async fn remove_leftover(
        &self,
        who: &Caller,
        target: LeftoverTarget,
    ) -> std::result::Result<RemoveLeftoverResult, Refused> {
        self.remove_leftover_with(who, target, |actor, instance_id| {
            let vault = self.0.vault.clone();
            async move {
                tokio::task::spawn_blocking(move || {
                    vault.destroy_system_credentials_by_field(
                        &actor,
                        VAULT_INSTANCE_MARKER_KEY,
                        &instance_id,
                    )
                })
                .await
                .map_err(|e| anyhow!("plugin leftover vault cleanup task failed: {e}"))?
                .map_err(|e| anyhow!("plugin leftover vault credentials not revoked: {e}"))
            }
        })
        .await
    }

    async fn remove_leftover_with<F, Fut>(
        &self,
        who: &Caller,
        target: LeftoverTarget,
        revoke_instance_vault: F,
    ) -> std::result::Result<RemoveLeftoverResult, Refused>
    where
        F: FnOnce(String, String) -> Fut,
        Fut: std::future::Future<Output = Result<usize>>,
    {
        self.remove_leftover_with_probe(
            who,
            target,
            |t| match t {
                LeftoverTarget::Install { store, plugin } => {
                    self.classify_install_entry(store, plugin)
                }
                LeftoverTarget::Instance { id } => self.classify_instance_entry(id),
            },
            revoke_instance_vault,
        )
        .await
    }

    async fn remove_leftover_with_probe<P, F, Fut>(
        &self,
        who: &Caller,
        target: LeftoverTarget,
        probe: P,
        revoke_instance_vault: F,
    ) -> std::result::Result<RemoveLeftoverResult, Refused>
    where
        P: FnOnce(&LeftoverTarget) -> EntryProbe,
        F: FnOnce(String, String) -> Fut,
        Fut: std::future::Future<Output = Result<usize>>,
    {
        match &target {
            LeftoverTarget::Install { store, plugin } => {
                if !safe_entry_name(store) || !safe_entry_name(plugin) {
                    return Err(Refused::rule(steve_i18n::t!(
                        "hub.plugins.leftover_invalid_id"
                    )));
                }
            }
            LeftoverTarget::Instance { id } => {
                if !safe_entry_name(id) {
                    return Err(Refused::rule(steve_i18n::t!(
                        "hub.plugins.leftover_invalid_id"
                    )));
                }
            }
        }

        let _g = self.0.change.lock().await;
        match &target {
            LeftoverTarget::Install { store, plugin } => {
                check_no_symlink_ancestors(&self.0.dir, &["installed", store])?;
                if self.is_install_active(store, plugin) {
                    return Err(Refused::conflict(steve_i18n::t!(
                        "hub.plugins.leftover_in_use"
                    )));
                }
            }
            LeftoverTarget::Instance { id } => {
                check_no_symlink_ancestors(&self.0.dir, &["instances"])?;
                if self.is_instance_active(id) {
                    return Err(Refused::conflict(steve_i18n::t!(
                        "hub.plugins.leftover_in_use"
                    )));
                }
            }
        }

        let entry = match probe(&target) {
            EntryProbe::Leftover { entry, io_kind } => {
                let transient_unreadable = !entry.reason.is_removable()
                    || (entry.reason == LeftoverReason::Unreadable
                        && !matches!(io_kind, None | Some(std::io::ErrorKind::PermissionDenied)));
                if transient_unreadable {
                    tracing::warn!(
                        kind = entry.kind.as_str(),
                        key = %entry.key,
                        reason = entry.reason.as_str(),
                        io_kind = ?io_kind,
                        "refusing to remove plugin leftover because manifest read failed transiently"
                    );
                    return Err(Refused::Rule(
                        503,
                        steve_i18n::t!("hub.plugins.leftover_temporarily_unreadable"),
                    ));
                }
                entry
            }
            EntryProbe::ValidV2 => {
                return Err(Refused::conflict(steve_i18n::t!(
                    "hub.plugins.leftover_is_v2"
                )));
            }
            EntryProbe::Missing | EntryProbe::NotTracked => {
                return Err(Refused::NotFound(steve_i18n::t!(
                    "hub.plugins.leftover_not_found"
                )));
            }
        };

        let (kind, path, cleanup_parent, instance_id) = match target {
            LeftoverTarget::Install { store, plugin } => {
                let store_dir = self.0.dir.join("installed").join(&store);
                let plugin_dir = store_dir.join(&plugin);
                (LeftoverKind::Install, plugin_dir, Some(store_dir), None)
            }
            LeftoverTarget::Instance { id } => {
                let inst_dir = self.instance_dir(&id);
                (LeftoverKind::Instance, inst_dir, None, Some(id))
            }
        };

        // Revoke exact-matched Vault credentials BEFORE touching the directory so any Vault
        // failure preserves the leftover entry on disk for retry instead of orphaning secrets.
        let revoked_vault_items = if let Some(ref inst_id) = instance_id {
            match revoke_instance_vault(who.me.clone(), inst_id.clone()).await {
                Ok(n) => n,
                Err(e) => {
                    tracing::error!(
                        kind = kind.as_str(),
                        key = %entry.key,
                        actor = %who.me,
                        error = %format_args!("{e:#}"),
                        "failed revoking vault credentials for plugin leftover"
                    );
                    record_leftover_removal_metric(kind, "error");
                    return Err(Refused::Rule(
                        500,
                        steve_i18n::t!("hub.plugins.leftover_vault_revoke_failed"),
                    ));
                }
            }
        } else {
            0
        };

        if let Some(ref inst_id) = instance_id {
            // Re-validate ancestor directories after the async Vault revocation boundary in case
            // an external actor swapped `plugins/instances` to a symlink during `.await`.
            if let Err(err) = check_no_symlink_ancestors(&self.0.dir, &["instances"]) {
                record_leftover_removal_metric(kind, "error");
                if revoked_vault_items > 0 {
                    tracing::warn!(
                        kind = kind.as_str(),
                        key = %entry.key,
                        revoked_vault_items,
                        actor = %who.me,
                        "leftover ancestor check failed after revoking vault credentials; directory was not deleted"
                    );
                }
                return Err(err);
            }
            self.forget_instance_secret(inst_id);
        }

        if let Err(e) = remove_leftover_path(&path) {
            record_leftover_removal_metric(kind, "error");
            if e.kind() == std::io::ErrorKind::NotFound {
                if revoked_vault_items > 0 {
                    tracing::warn!(
                        kind = kind.as_str(),
                        key = %entry.key,
                        revoked_vault_items,
                        actor = %who.me,
                        "leftover directory disappeared after revoking vault credentials"
                    );
                }
                self.refresh_leftovers(false);
                return Err(Refused::NotFound(steve_i18n::t!(
                    "hub.plugins.leftover_not_found"
                )));
            }
            if revoked_vault_items > 0 {
                tracing::warn!(
                    kind = kind.as_str(),
                    key = %entry.key,
                    revoked_vault_items,
                    actor = %who.me,
                    error = %e,
                    "failed deleting leftover directory after revoking vault credentials"
                );
            } else {
                tracing::error!(
                    kind = kind.as_str(),
                    key = %entry.key,
                    actor = %who.me,
                    error = %e,
                    "failed deleting leftover directory"
                );
            }
            return Err(Refused::Rule(
                500,
                steve_i18n::t!("hub.plugins.leftover_remove_failed"),
            ));
        }

        if let Some(parent) = cleanup_parent {
            let _ = std::fs::remove_dir(&parent);
        }

        self.refresh_leftovers(false);
        drop(_g);

        record_leftover_removal_metric(kind, "ok");
        tracing::info!(
            kind = kind.as_str(),
            key = %entry.key,
            reason = entry.reason.as_str(),
            revoked_vault_items,
            actor = %who.me,
            "removed unsupported plugin leftover"
        );
        self.audit(
            &who.ws,
            &who.me,
            audit::PluginAuditEvent::LeftoverRemove(audit::LeftoverRemoveDetail {
                kind: entry.kind,
                key: entry.key,
                store: entry.store,
                plugin: entry.plugin,
                instance: entry.id,
                reason: entry.reason,
                revoked_vault_items,
            }),
        )
        .await;

        Ok(RemoveLeftoverResult {
            revoked_vault_items,
        })
    }

    fn find_plugin_in_other_store(&self, store: &str, plugin: &str) -> Option<String> {
        for other_store in subdirs(&self.0.dir.join("installed")) {
            if other_store != store && self.installed(&other_store, plugin).is_some() {
                return Some(other_store);
            }
        }
        None
    }

    /// Installs the latest compatible version (or `requested_version` when specified), retaining
    /// the previous version in the rollback cache. When upgrading a plugin, probes candidate
    /// companion daemons and running instances BEFORE committing `installed.json` or pruning old
    /// rollback versions, and automatically restores the previous version (preserving its rollback
    /// history) if readiness fails.
    pub async fn install(
        &self,
        who: &Caller,
        store: &str,
        plugin: &str,
        requested_version: Option<&str>,
    ) -> Result<Installed, Refused> {
        let guard = self.0.change.lock().await;
        self.install_locked(who, store, plugin, requested_version, &guard)
            .await
    }

    async fn install_locked(
        &self,
        who: &Caller,
        store: &str,
        plugin: &str,
        requested_version: Option<&str>,
        _guard: &tokio::sync::MutexGuard<'_, StoreSyncEpochs>,
    ) -> Result<Installed, Refused> {
        if let Some(other_store) = self.find_plugin_in_other_store(store, plugin) {
            return Err(Refused::conflict(steve_i18n::t!(
                "hub.plugins.id_conflict",
                plugin = plugin,
                store = other_store
            )));
        }
        let previous = self.installed(store, plugin);
        let rec = self.store(store)?;
        let p = rec
            .index
            .as_ref()
            .and_then(|i| i.plugins.iter().find(|p| p.id == plugin))
            .ok_or_else(|| Refused::NotFound(steve_i18n::t!("hub.plugins.no_plugin")))?;
        let target_ver = match requested_version {
            Some(ver) => {
                let v = p.version(ver).ok_or_else(|| {
                    Refused::NotFound(steve_i18n::t!("hub.plugins.no_version", version = ver))
                })?;
                if let Some(reason) = v.unsupported(&p.kind, self.hub_version()) {
                    return Err(unsupported_plugin_error(reason));
                }
                v
            }
            None => p.compatible_version(self.hub_version()).ok_or_else(|| {
                unsupported_plugin_error(
                    p.unsupported(self.hub_version())
                        .unwrap_or("protocol_newer"),
                )
            })?,
        };
        let artifact = target_ver.artifact(self.target()).ok_or_else(|| {
            Refused::rule(steve_i18n::t!(
                "hub.plugins.no_build",
                target = self.target()
            ))
        })?;

        let active: Vec<Instance> = self
            .instances()
            .into_iter()
            .filter(|i| i.store == store && i.plugin == plugin && i.connection.is_some())
            .collect();
        // Refuse BEFORE downloading or switching `installed.json` if the target version introduces
        // (or switches scope to) a companion with required fields while active instances exist.
        self.preflight_companion_switch(store, plugin, target_ver, &active)?;

        let address = Address::parse(&rec.address)?;
        let at = address.artifact_location(&artifact.url)?;
        let bearer = self.store_bearer(&rec).await?;
        let dir = self.plugin_dir(store, plugin);
        let extras = target_ver.extra_executables();
        if let Err(e) = install::install(
            &self.0.http,
            InstallArgs {
                address: &address,
                at: &at,
                sha256: &artifact.sha256,
                expected_size: artifact.size_bytes,
                bearer: bearer.as_deref().map(String::as_str),
                plugin_dir: &dir,
                version: &target_ver.version,
                entry: &target_ver.entry,
                extra_executables: &extras,
                executable: p.is_executable(),
                check: if p.is_executable() {
                    no_check
                } else {
                    check_theme
                },
            },
        )
        .await
        {
            let op = if previous.is_some() {
                "upgrade"
            } else {
                "install"
            };
            record_lifecycle_metric(plugin, op, "error");
            return Err(Refused::rule(strip_url_queries(&format!("{e:#}"))));
        }

        let removed_stops = self.plan_removed_companion_stops(
            store,
            plugin,
            previous
                .as_ref()
                .and_then(|prev| prev.current.version.companion.as_ref()),
            target_ver.companion.as_ref(),
            &active,
        );
        let newly_provisioned = self
            .provision_missing_zero_field_companions(who, store, plugin, target_ver, &active)
            .await?;

        let new_ver = InstalledVersion {
            plugin: p.meta(),
            version: target_ver.clone(),
            sha256: artifact.sha256.to_ascii_lowercase(),
            installed: now(),
        };
        let prev_slot = match &previous {
            Some(prev) if prev.current.version.version != new_ver.version.version => {
                Some(prev.current.clone())
            }
            Some(prev) => prev.previous.clone(),
            None => None,
        };
        let done = Installed {
            store: store.to_owned(),
            current: new_ver.clone(),
            previous: prev_slot.clone(),
        };
        let is_version_change = previous
            .as_ref()
            .is_some_and(|prev| prev.current.version.version != done.current.version.version);

        // Probe candidate companion daemon(s) and active instances BEFORE mutating `installed.json`
        // or pruning old rollback versions when switching versions: if candidate readiness fails,
        // `installed.json` (including its cached `previous` version) and the prior rollback cache
        // remain completely intact.
        let mut companion_restarted: Option<String> = None;
        if is_version_change {
            let committed = Arc::new(AtomicBool::new(false));
            let mut realigned: Vec<RealignedCompanion> = Vec::new();
            let mut failure: Option<(String, String)> = None;

            match self
                .restart_companions_for_version(
                    store,
                    plugin,
                    &done.current.version,
                    &active,
                    self.0.upgrade_ready_within,
                    Some(committed.clone()),
                )
                .await
            {
                Ok((restarted_id, pending)) => {
                    companion_restarted = restarted_id;
                    realigned = pending;
                }
                Err((failed_id, detail)) => failure = Some((failed_id, detail)),
            }

            if failure.is_none() && !active.is_empty() {
                for i in &active {
                    self.0
                        .runner
                        .restart(self.spec_for_candidate(
                            i,
                            done.current.version.clone(),
                            committed.clone(),
                        ))
                        .await;
                }
                for i in &active {
                    #[cfg(unix)]
                    let ready_res = {
                        let plugins = self.clone();
                        let inst_id = i.id.clone();
                        self.0
                            .runner
                            .ready_plugin_with(
                                &i.id,
                                move || plugins.live_plugin_socket(&inst_id),
                                &i.plugin,
                                self.0.upgrade_ready_within,
                            )
                            .await
                    };
                    #[cfg(not(unix))]
                    let ready_res: Result<(), String> =
                        Err("channel.v2 Unix socket plugins require Unix".into());
                    if let Err(why) = ready_res {
                        let tail = run::log_tail(&self.instance_dir(&i.id), 5);
                        let detail = if tail.is_empty() {
                            why
                        } else {
                            format!("{why}\n{tail}")
                        };
                        failure = Some((i.id.clone(), detail));
                        break;
                    }
                }
            }

            if let Some((failed_id, detail)) = failure {
                let orig_prev = previous.as_ref().expect("version change has previous");
                let prev_ver = &orig_prev.current;
                let prev_version_str = prev_ver.version.version.clone();
                tracing::warn!(
                    store,
                    plugin,
                    process = %failed_id,
                    from = %prev_version_str,
                    to = %new_ver.version.version,
                    "plugin upgrade failed readiness; rolling back automatically"
                );
                self.revert_provisioned_companions(newly_provisioned).await;
                let prev_supported = prev_ver
                    .version
                    .unsupported(&orig_prev.current.plugin.kind, self.hub_version())
                    .is_none();
                if prev_supported {
                    if let Err((_, restore_err)) = self
                        .restart_companions_for_version(
                            store,
                            plugin,
                            &prev_ver.version,
                            &active,
                            self.0.upgrade_ready_within,
                            None,
                        )
                        .await
                    {
                        tracing::warn!(
                            store,
                            plugin,
                            "previous companion did not recover during auto-rollback: {restore_err}"
                        );
                    }
                    for i in &active {
                        self.0.runner.restart(self.spec(i)).await;
                    }
                } else {
                    tracing::warn!(
                        store,
                        plugin,
                        from = %prev_version_str,
                        "previous plugin version is unsupported by this Hub; leaving instances stopped after auto-rollback"
                    );
                }
                let keep_cur = Some(orig_prev.current.version.version.as_str());
                let keep_prev = orig_prev
                    .previous
                    .as_ref()
                    .map(|pv| pv.version.version.as_str());
                if keep_cur != Some(new_ver.version.version.as_str())
                    && keep_prev != Some(new_ver.version.version.as_str())
                {
                    let _ = remove_dir_tree(&dir.join(&new_ver.version.version));
                }
                if let Some(comp) = prev_ver.version.companion.as_ref().or(done
                    .current
                    .version
                    .companion
                    .as_ref())
                {
                    companion::record_lifecycle_metric(
                        plugin,
                        &comp.id,
                        "upgrade",
                        "auto_rollback",
                    );
                }
                record_lifecycle_metric(plugin, "upgrade", "auto_rollback");
                self.audit(
                    &who.ws,
                    &who.me,
                    audit::PluginAuditEvent::Upgrade(audit::UpgradeDetail {
                        plugin: plugin.to_owned(),
                        store: store.to_owned(),
                        from: prev_version_str.clone(),
                        to: new_ver.version.version.clone(),
                        sha256: new_ver.sha256.clone(),
                        auto_rollback: true,
                    }),
                )
                .await;
                return Err(Refused::Rule(
                    502,
                    steve_i18n::t!(
                        "hub.plugins.upgrade_rolled_back",
                        to = new_ver.version.version,
                        from = prev_version_str,
                        detail = detail
                    ),
                ));
            }

            if let Err(e) = self.commit_realigned_companions(&realigned).and_then(|()| {
                write_json(&dir.join("installed.json"), &done)
                    .and_then(|()| self.write_lockfile())
                    .map_err(Refused::from)
            }) {
                self.revert_provisioned_companions(newly_provisioned).await;
                let prev_supported = previous.as_ref().is_some_and(|orig_prev| {
                    orig_prev
                        .current
                        .version
                        .unsupported(&orig_prev.current.plugin.kind, self.hub_version())
                        .is_none()
                });
                if prev_supported {
                    if let Some(orig_prev) = previous.as_ref() {
                        let _ = self
                            .restart_companions_for_version(
                                store,
                                plugin,
                                &orig_prev.current.version,
                                &active,
                                self.0.upgrade_ready_within,
                                None,
                            )
                            .await;
                    }
                    for i in &active {
                        self.0.runner.restart(self.spec(i)).await;
                    }
                }
                return Err(e);
            }
            committed.store(true, Ordering::Release);
            for i in &active {
                self.record_instance_secret(i);
            }
            prune_versions(
                &dir,
                &done.current.version.version,
                done.previous.as_ref().map(|v| v.version.version.as_str()),
            );
        } else {
            if let Err(e) =
                write_json(&dir.join("installed.json"), &done).and_then(|()| self.write_lockfile())
            {
                self.revert_provisioned_companions(newly_provisioned).await;
                return Err(e.into());
            }
            prune_versions(
                &dir,
                &done.current.version.version,
                done.previous.as_ref().map(|v| v.version.version.as_str()),
            );
            if previous.is_some() {
                match self
                    .restart_companions_for_version(
                        store,
                        plugin,
                        &done.current.version,
                        &active,
                        self.0.upgrade_ready_within,
                        None,
                    )
                    .await
                {
                    Ok((restarted_id, _)) => companion_restarted = restarted_id,
                    Err((_, detail)) => {
                        self.revert_provisioned_companions(newly_provisioned).await;
                        if let Some(comp) = &done.current.version.companion {
                            companion::record_lifecycle_metric(plugin, &comp.id, "start", "error");
                        }
                        return Err(Refused::Rule(
                            502,
                            steve_i18n::t!("hub.plugins.companion_not_started", detail = detail),
                        ));
                    }
                }
                for i in &active {
                    self.record_instance_secret(i);
                    self.0.runner.restart(self.spec(i)).await;
                }
            }
        }

        self.record_removed_companion_stops(who, store, plugin, removed_stops)
            .await;
        tracing::info!(
            store,
            plugin,
            version = %done.current.version.version,
            "plugin installed"
        );

        let (op, event) = match previous {
            None => (
                "install",
                audit::PluginAuditEvent::Install(audit::InstallDetail {
                    plugin: done.current.plugin.id.clone(),
                    store: store.to_owned(),
                    version: done.current.version.version.clone(),
                    sha256: done.current.sha256.clone(),
                    kind: done.current.plugin.kind.clone(),
                    reinstalled: false,
                }),
            ),
            Some(prev) => match done
                .current
                .version
                .semver()
                .cmp(&prev.current.version.semver())
            {
                std::cmp::Ordering::Greater => (
                    "upgrade",
                    audit::PluginAuditEvent::Upgrade(audit::UpgradeDetail {
                        plugin: done.current.plugin.id.clone(),
                        store: store.to_owned(),
                        from: prev.current.version.version,
                        to: done.current.version.version.clone(),
                        sha256: done.current.sha256.clone(),
                        auto_rollback: false,
                    }),
                ),
                std::cmp::Ordering::Less => (
                    "rollback",
                    audit::PluginAuditEvent::Rollback(audit::RollbackDetail {
                        plugin: done.current.plugin.id.clone(),
                        store: store.to_owned(),
                        from: prev.current.version.version,
                        to: done.current.version.version.clone(),
                        sha256: done.current.sha256.clone(),
                    }),
                ),
                std::cmp::Ordering::Equal => (
                    "install",
                    audit::PluginAuditEvent::Install(audit::InstallDetail {
                        plugin: done.current.plugin.id.clone(),
                        store: store.to_owned(),
                        version: done.current.version.version.clone(),
                        sha256: done.current.sha256.clone(),
                        kind: done.current.plugin.kind.clone(),
                        reinstalled: true,
                    }),
                ),
            },
        };
        if let Some(comp_id) = companion_restarted {
            let comp_op = match op {
                "upgrade" => "upgrade",
                "rollback" => "rollback",
                _ => "start",
            };
            companion::record_lifecycle_metric(plugin, &comp_id, comp_op, "ok");
        }
        record_lifecycle_metric(plugin, op, "ok");
        self.audit(&who.ws, &who.me, event).await;
        Ok(done)
    }

    /// Rolls an installed plugin back to its locally cached `previous` version (instant, zero
    /// network download) or to an explicit older historical version listed in its store's
    /// `versions[]`, holding `change` continuously with no TOCTOU lock drop. Probes any bundled
    /// companion daemon and dependent plugin instances BEFORE committing `installed.json`,
    /// restoring the prior version intact if readiness fails.
    pub async fn rollback(
        &self,
        who: &Caller,
        store: &str,
        plugin: &str,
        target_version: Option<&str>,
    ) -> Result<Installed, Refused> {
        let guard = self.0.change.lock().await;
        let cur = self
            .installed(store, plugin)
            .ok_or_else(|| Refused::NotFound(steve_i18n::t!("hub.plugins.not_installed")))?;
        if let Some(want) = target_version {
            if want.len() > index::MAX_VERSION_BYTES {
                return Err(Refused::rule("rollback version is too long"));
            }
            let want_ver = semver::Version::parse(want)
                .map_err(|_| Refused::rule(format!("invalid rollback version {want:?}")))?;
            if want_ver >= cur.current.version.semver() {
                return Err(Refused::rule(
                    "rollback version must be older than the currently installed version",
                ));
            }
        }
        let dir = self.plugin_dir(store, plugin);
        let cached_prev = cur
            .previous
            .as_ref()
            .filter(|p| subdirs(&dir).iter().any(|d| d == &p.version.version));
        let use_cached = match target_version {
            None => true,
            Some(want) => cached_prev.is_some_and(|p| p.version.version == want),
        };
        if !use_cached {
            return self
                .install_locked(who, store, plugin, target_version, &guard)
                .await;
        }
        let Some(prev) = cached_prev.cloned() else {
            return Err(Refused::rule(steve_i18n::t!("hub.plugins.no_previous")));
        };
        if let Some(reason) = prev
            .version
            .unsupported(&prev.plugin.kind, self.hub_version())
        {
            return Err(unsupported_plugin_error(reason));
        }
        let active: Vec<Instance> = self
            .instances()
            .into_iter()
            .filter(|i| i.store == store && i.plugin == plugin && i.connection.is_some())
            .collect();
        self.preflight_companion_switch(store, plugin, &prev.version, &active)?;

        let removed_stops = self.plan_removed_companion_stops(
            store,
            plugin,
            cur.current.version.companion.as_ref(),
            prev.version.companion.as_ref(),
            &active,
        );
        let newly_provisioned = self
            .provision_missing_zero_field_companions(who, store, plugin, &prev.version, &active)
            .await?;

        let from_ver = cur.current.version.version.clone();
        let done = Installed {
            store: store.to_owned(),
            current: prev,
            previous: Some(cur.current.clone()),
        };

        let committed = Arc::new(AtomicBool::new(false));
        let mut realigned: Vec<RealignedCompanion> = Vec::new();
        let mut comp_failed = false;
        let mut failure: Option<String> = None;
        let comp_restarted = match self
            .restart_companions_for_version(
                store,
                plugin,
                &done.current.version,
                &active,
                self.0.upgrade_ready_within,
                Some(committed.clone()),
            )
            .await
        {
            Ok((id, pending)) => {
                realigned = pending;
                id
            }
            Err((_, detail)) => {
                comp_failed = true;
                failure = Some(detail);
                None
            }
        };

        if failure.is_none() && !active.is_empty() {
            for i in &active {
                self.0
                    .runner
                    .restart(self.spec_for_candidate(
                        i,
                        done.current.version.clone(),
                        committed.clone(),
                    ))
                    .await;
            }
            for i in &active {
                #[cfg(unix)]
                let ready_res = {
                    let plugins = self.clone();
                    let inst_id = i.id.clone();
                    self.0
                        .runner
                        .ready_plugin_with(
                            &i.id,
                            move || plugins.live_plugin_socket(&inst_id),
                            &i.plugin,
                            self.0.upgrade_ready_within,
                        )
                        .await
                };
                #[cfg(not(unix))]
                let ready_res: Result<(), String> =
                    Err("channel.v2 Unix socket plugins require Unix".into());
                if let Err(why) = ready_res {
                    let tail = run::log_tail(&self.instance_dir(&i.id), 5);
                    let detail = if tail.is_empty() {
                        why
                    } else {
                        format!("{why}\n{tail}")
                    };
                    failure = Some(detail);
                    break;
                }
            }
        }

        if let Some(detail) = failure {
            tracing::warn!(
                store,
                plugin,
                from = %from_ver,
                to = %done.current.version.version,
                "cached rollback failed readiness; keeping previous active version"
            );
            self.revert_provisioned_companions(newly_provisioned).await;
            if let Err((_, restore_err)) = self
                .restart_companions_for_version(
                    store,
                    plugin,
                    &cur.current.version,
                    &active,
                    self.0.upgrade_ready_within,
                    None,
                )
                .await
            {
                tracing::warn!(
                    store,
                    plugin,
                    "companion did not recover after failed rollback: {restore_err}"
                );
            }
            for i in &active {
                self.0.runner.restart(self.spec(i)).await;
            }
            if let Some(comp) = &done.current.version.companion {
                companion::record_lifecycle_metric(plugin, &comp.id, "rollback", "error");
            }
            record_lifecycle_metric(plugin, "rollback", "error");
            let msg = if comp_failed {
                steve_i18n::t!("hub.plugins.companion_not_started", detail = detail)
            } else {
                steve_i18n::t!("hub.plugins.not_started", detail = detail)
            };
            return Err(Refused::Rule(502, msg));
        }

        if let Err(e) = self.commit_realigned_companions(&realigned).and_then(|()| {
            write_json(&dir.join("installed.json"), &done)
                .and_then(|()| self.write_lockfile())
                .map_err(Refused::from)
        }) {
            self.revert_provisioned_companions(newly_provisioned).await;
            let _ = self
                .restart_companions_for_version(
                    store,
                    plugin,
                    &cur.current.version,
                    &active,
                    self.0.upgrade_ready_within,
                    None,
                )
                .await;
            for i in &active {
                self.0.runner.restart(self.spec(i)).await;
            }
            return Err(e);
        }
        committed.store(true, Ordering::Release);
        for i in &active {
            self.record_instance_secret(i);
        }

        self.record_removed_companion_stops(who, store, plugin, removed_stops)
            .await;
        if let Some(comp_id) = comp_restarted {
            companion::record_lifecycle_metric(plugin, &comp_id, "rollback", "ok");
        }
        tracing::info!(
            store,
            plugin,
            from = %from_ver,
            to = %done.current.version.version,
            "plugin rolled back from local cache"
        );
        record_lifecycle_metric(plugin, "rollback", "ok");
        self.audit(
            &who.ws,
            &who.me,
            audit::PluginAuditEvent::Rollback(audit::RollbackDetail {
                plugin: plugin.to_owned(),
                store: store.to_owned(),
                from: from_ver,
                to: done.current.version.version.clone(),
                sha256: done.current.sha256.clone(),
            }),
        )
        .await;
        Ok(done)
    }

    /// Removes an installed plugin nobody is connected through, stopping any shared companion
    /// daemon and destroying its Vault secrets. Preserves `daemons/<store>/<plugin>/data/` unless
    /// `purge_data` is true.
    pub async fn uninstall(
        &self,
        who: &Caller,
        store: &str,
        plugin: &str,
        purge_data: bool,
    ) -> Result<(), Refused> {
        let _g = self.0.change.lock().await;
        let Some(prev) = self.installed(store, plugin) else {
            return Err(Refused::NotFound(steve_i18n::t!(
                "hub.plugins.not_installed"
            )));
        };
        if self
            .instances()
            .iter()
            .any(|i| i.store == store && i.plugin == plugin)
        {
            return Err(Refused::conflict(steve_i18n::t!(
                "hub.plugins.plugin_in_use"
            )));
        }
        let shared_id = companion::shared_runner_id(store, plugin);
        let ddir = self.daemon_dir(store, plugin);
        let stopped_companion = self.companion_state(&ddir);
        let had_active_companion = !matches!(self.status(&shared_id), Status::Stopped)
            || (prev.current.version.companion.is_some()
                && stopped_companion
                    .as_ref()
                    .is_some_and(|st| st.secret_item.is_some()));

        self.0.runner.stop(&shared_id).await;
        self.take_companion_endpoint(&shared_id);
        #[cfg(unix)]
        if let Some(st) = &stopped_companion
            && st.socket.is_some()
            && !st.listen.is_empty()
        {
            companion::unlink_stale_socket(Path::new(&st.listen));
        }

        // Destroy Vault secret BEFORE touching `daemon.json` or removing plugin binaries so any
        // Vault failure surfaces loudly instead of silently leaking secrets.
        if let Some(mut st) = stopped_companion.clone() {
            if let Some(item_id) = st.secret_item.take() {
                self.destroy_secret_item(&st.ws, &who.me, &item_id)
                    .await
                    .map_err(|e| Refused::Rule(500, format!("{e:#}")))?;
            }
            if purge_data {
                remove_dir_if_exists(&ddir)?;
            } else {
                st.config.clear();
                self.write_private_in_tree(
                    "daemons",
                    &ddir.join(companion::COMPANION_STATE_FILE),
                    &st,
                )?;
            }
        } else if purge_data {
            remove_dir_if_exists(&ddir)?;
        }
        remove_dir_tree(&self.plugin_dir(store, plugin))?;
        self.write_lockfile_without(Some((store, plugin)))?;
        tracing::info!(store, plugin, purge_data, "plugin uninstalled");
        if had_active_companion && let Some(st) = stopped_companion {
            companion::record_lifecycle_metric(plugin, &st.companion, "stop", "ok");
            self.audit(
                &who.ws,
                &who.me,
                audit::PluginAuditEvent::CompanionStop(audit::CompanionStopDetail {
                    plugin: plugin.to_owned(),
                    store: store.to_owned(),
                    companion: st.companion,
                    scope: companion::scope_code(st.scope).to_owned(),
                    reason: audit::StopReason::Uninstalled,
                }),
            )
            .await;
        }
        record_lifecycle_metric(plugin, "uninstall", "ok");
        self.audit(
            &who.ws,
            &who.me,
            audit::PluginAuditEvent::Uninstall(audit::UninstallDetail {
                plugin: plugin.to_owned(),
                store: store.to_owned(),
                version: prev.current.version.version,
                disconnected_connections: 0,
                purged_data: purge_data,
            }),
        )
        .await;
        Ok(())
    }

    pub fn instances(&self) -> Vec<Instance> {
        let dir = self.0.dir.join("instances");
        subdirs(&dir)
            .iter()
            .filter_map(|id| read_json(&dir.join(id).join("instance.json")).ok())
            .collect()
    }

    fn prepare_companion_secrets(
        &self,
        dir: &Path,
        fallback: &CompanionState,
        committed: Option<&AtomicBool>,
    ) -> Result<run::PreparedSecrets> {
        let cur = match committed {
            Some(flag) if !flag.load(Ordering::Acquire) => fallback.clone(),
            _ => self
                .companion_state(dir)
                .unwrap_or_else(|| fallback.clone()),
        };
        let res = (|| -> Result<run::PreparedSecrets> {
            let item_id = cur.secret_item.as_deref().ok_or_else(|| {
                anyhow!(
                    "plugin companion {} has no vault secret item; configure it again",
                    cur.id
                )
            })?;
            self.0
                .vault
                .with_credential(
                    &cur.ws,
                    item_id,
                    &cur.id,
                    companion::COMPANION_START_SECRET_PURPOSE,
                    |cred| -> Result<run::PreparedSecrets> {
                        let token =
                            cred.text(companion::VAULT_COMPANION_TOKEN_KEY)
                                .ok_or_else(|| {
                                    anyhow!(
                                        "companion secret item is missing {}",
                                        companion::VAULT_COMPANION_TOKEN_KEY
                                    )
                                })?;
                        let mut merged: BTreeMap<&str, &str> = BTreeMap::new();
                        for (k, v) in &cur.config {
                            merged.insert(k.as_str(), v.as_str());
                        }
                        for label in cred.labels() {
                            if label == companion::VAULT_COMPANION_TOKEN_KEY {
                                continue;
                            }
                            if let Some(val) = cred.text(label) {
                                merged.insert(label, val);
                            }
                        }
                        let mut config_json =
                            Zeroizing::new(Vec::with_capacity(INITIAL_SECRET_JSON_CAPACITY));
                        serde_json::to_writer(&mut *config_json, &merged)?;
                        Ok(run::PreparedSecrets {
                            config_json,
                            token: Some(Zeroizing::new(token.as_bytes().to_vec())),
                            companion_token: None,
                        })
                    },
                )
                .map_err(|e| anyhow!("companion vault secret unavailable: {e}"))?
        })();
        let outcome = if res.is_ok() { "ok" } else { "error" };
        metrics::counter!(
            "steve_plugin_secret_inject_total",
            "plugin" => cur.plugin,
            "outcome" => outcome
        )
        .increment(1);
        res
    }

    fn read_companion_token(
        &self,
        state: &CompanionState,
        requester: &str,
    ) -> Result<Zeroizing<Vec<u8>>> {
        let item_id = state.secret_item.as_deref().ok_or_else(|| {
            anyhow!(
                "companion {} is not configured (missing vault secret item)",
                state.id
            )
        })?;
        self.0
            .vault
            .with_credential(
                &state.ws,
                item_id,
                requester,
                companion::PLUGIN_COMPANION_SECRET_PURPOSE,
                |cred| -> Result<Zeroizing<Vec<u8>>> {
                    let tok = cred
                        .text(companion::VAULT_COMPANION_TOKEN_KEY)
                        .ok_or_else(|| {
                            anyhow!(
                                "companion secret item is missing {}",
                                companion::VAULT_COMPANION_TOKEN_KEY
                            )
                        })?;
                    Ok(Zeroizing::new(tok.as_bytes().to_vec()))
                },
            )
            .map_err(|e| anyhow!("companion token unavailable: {e}"))?
    }

    fn companion_spec(
        &self,
        state: &CompanionState,
        dir: PathBuf,
        comp: &CompanionSpec,
        candidate_version: Option<(String, String)>,
        committed: Option<Arc<AtomicBool>>,
    ) -> Spec {
        let this = self.clone();
        let (store, plugin) = (state.store.clone(), state.plugin.clone());
        let listen_plugins = self.clone();
        let listen_dir = dir.clone();
        let listen_fallback = state.clone();
        let listen_health = comp.health.clone();
        let listen_committed = committed.clone();
        let exe_committed = committed.clone();
        let secret_plugins = self.clone();
        let secret_dir = dir.clone();
        let secret_state = state.clone();
        let secret_committed = committed;
        let stop_plugins = self.clone();
        let stop_id = state.id.clone();
        let last_endpoint_gen = Arc::new(AtomicU64::new(0));
        let listen_gen = last_endpoint_gen.clone();
        let stop_gen = last_endpoint_gen;
        let crash_plugins = self.clone();
        let crash_store = state.store.clone();
        let crash_plugin = state.plugin.clone();
        let crash_companion = state.companion.clone();
        let crash_scope = companion::scope_code(state.scope).to_owned();
        let crash_ws = state.ws.clone();
        let on_crash_alert = Arc::new(move |alert: run::CrashAlert| {
            let plugins = crash_plugins.clone();
            let ws = crash_ws.clone();
            let event = audit::PluginAuditEvent::CompanionCrash(audit::CompanionCrashDetail {
                plugin: crash_plugin.clone(),
                store: crash_store.clone(),
                companion: crash_companion.clone(),
                scope: crash_scope.clone(),
                consecutive_failures: alert.consecutive_failures,
                error: audit::bound_error(&alert.error),
            });
            tokio::spawn(async move {
                plugins.audit(&ws, audit::HUB_ACTOR, event).await;
            });
        });
        let on_stop = Arc::new(move || {
            let epoch = stop_gen.load(Ordering::Acquire);
            if epoch != 0
                && let Some(ep) = stop_plugins.take_companion_endpoint_if_gen(&stop_id, epoch)
            {
                #[cfg(unix)]
                if let RuntimeEndpoint::UnixSocket(path) = ep {
                    companion::unlink_stale_socket(&path);
                }
            }
        });
        Spec {
            id: state.id.clone(),
            role: Role::Companion,
            plugin: state.plugin.clone(),
            companion: Some(state.companion.clone()),
            dir,
            listen: Arc::new(move || {
                let cur = match &listen_committed {
                    Some(flag) if !flag.load(Ordering::Acquire) => listen_fallback.clone(),
                    _ => listen_plugins
                        .companion_state(&listen_dir)
                        .unwrap_or_else(|| listen_fallback.clone()),
                };
                let ep = companion::prepare_runtime_endpoint(
                    &listen_plugins.0.home,
                    &cur,
                    &listen_health,
                )?;
                let listen_str = ep.listen_string();
                let epoch = listen_plugins.set_companion_endpoint(&cur.id, ep);
                listen_gen.store(epoch, Ordering::Release);
                Ok(listen_str)
            }),
            args: comp.args.clone(),
            extra_env: Arc::new(|| Ok(Vec::new())),
            exe: Box::new(move || {
                if let Some((ver, entry)) = &candidate_version
                    && exe_committed
                        .as_deref()
                        .is_none_or(|flag| !flag.load(Ordering::Acquire))
                {
                    return Ok(this.plugin_dir(&store, &plugin).join(ver).join(entry));
                }
                let done = this
                    .installed(&store, &plugin)
                    .ok_or_else(|| anyhow!("{store}/{plugin} is not installed"))?;
                let comp = done.current.version.companion.as_ref().ok_or_else(|| {
                    anyhow!("{store}/{plugin} does not declare a companion daemon")
                })?;
                Ok(this
                    .plugin_dir(&store, &plugin)
                    .join(&done.current.version.version)
                    .join(&comp.entry))
            }),
            secrets: Arc::new(move || {
                secret_plugins.prepare_companion_secrets(
                    &secret_dir,
                    &secret_state,
                    secret_committed.as_deref(),
                )
            }),
            on_crash_alert: Some(on_crash_alert),
            on_stop: Some(on_stop),
            owned_procs_dir: self.owned_procs_dir(),
        }
    }

    fn build_realigned_companion_state(
        &self,
        dir: &Path,
        comp: &CompanionSpec,
    ) -> Result<Option<CompanionState>, Refused> {
        let Some(mut st) = self.companion_state(dir) else {
            return Ok(None);
        };
        if st.secret_item.is_none() {
            return Ok(None);
        }
        let (listen, socket) =
            companion::allocate_persisted_listen(&self.0.home, &st.id, &comp.health)?;
        st.companion = comp.id.clone();
        st.scope = comp.scope;
        st.listen = listen;
        st.socket = socket;
        st.backup_data = comp.backup_data;
        Ok(Some(st))
    }

    fn commit_realigned_companions(&self, realigned: &[RealignedCompanion]) -> Result<(), Refused> {
        for r in realigned {
            self.write_private_in_tree(
                r.root_subdir,
                &r.dir.join(companion::COMPANION_STATE_FILE),
                &r.state,
            )?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_and_probe_companion(
        &self,
        state: &CompanionState,
        dir: PathBuf,
        comp: &CompanionSpec,
        within: Duration,
        restart: bool,
        candidate_version: Option<(String, String)>,
        committed: Option<Arc<AtomicBool>>,
    ) -> Result<(), String> {
        let spec = self.companion_spec(state, dir.clone(), comp, candidate_version, committed);
        if restart {
            self.0.runner.restart(spec).await;
        } else {
            self.0.runner.ensure(spec);
        }
        let started = Instant::now();
        let this = self.clone();
        let runner_id = state.id.clone();
        let res = self
            .0
            .runner
            .wait_ready_with(
                &state.id,
                move || {
                    this.get_companion_endpoint(&runner_id)
                        .map(|ep| ep.readiness_probe())
                },
                within,
            )
            .await;
        if res.is_ok() {
            companion::record_health_seconds(&state.plugin, &comp.id, started.elapsed());
        }
        res.map_err(|why| {
            let tail = run::log_tail_role(&dir, Role::Companion, 5);
            if tail.is_empty() {
                why
            } else {
                format!("{why}\n{tail}")
            }
        })
    }

    fn preflight_companion_switch(
        &self,
        store: &str,
        plugin: &str,
        target_ver: &PluginVersion,
        active: &[Instance],
    ) -> Result<(), Refused> {
        if active.is_empty() {
            return Ok(());
        }
        let Some(comp) = &target_ver.companion else {
            return Ok(());
        };
        if !comp.config.iter().any(|f| f.required) {
            return Ok(());
        }
        match comp.scope {
            CompanionScope::Shared => {
                let configured = self
                    .shared_companion_state(store, plugin)
                    .is_some_and(|st| st.secret_item.is_some());
                if !configured {
                    return Err(Refused::rule(steve_i18n::t!(
                        "hub.plugins.companion_not_configured"
                    )));
                }
            }
            CompanionScope::PerInstance => {
                for i in active {
                    let configured = self
                        .companion_state(&self.instance_companion_dir(&i.id))
                        .is_some_and(|st| st.secret_item.is_some());
                    if !configured {
                        return Err(Refused::rule(steve_i18n::t!(
                            "hub.plugins.companion_not_configured"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    fn plan_removed_companion_stops(
        &self,
        store: &str,
        plugin: &str,
        old_comp: Option<&CompanionSpec>,
        new_comp: Option<&CompanionSpec>,
        active: &[Instance],
    ) -> Vec<(String, CompanionScope)> {
        let Some(old) = old_comp else {
            return Vec::new();
        };
        let removed_or_switched = match new_comp {
            None => true,
            Some(nc) => nc.scope != old.scope,
        };
        if !removed_or_switched {
            return Vec::new();
        }
        let mut out = Vec::new();
        match old.scope {
            CompanionScope::Shared => {
                let id = companion::shared_runner_id(store, plugin);
                let active_shared = self
                    .shared_companion_state(store, plugin)
                    .is_some_and(|s| s.secret_item.is_some())
                    || !matches!(self.status(&id), Status::Stopped);
                if active_shared {
                    out.push((old.id.clone(), CompanionScope::Shared));
                }
            }
            CompanionScope::PerInstance => {
                for i in active {
                    let id = companion::instance_runner_id(&i.id);
                    let active_inst = self
                        .companion_state(&self.instance_companion_dir(&i.id))
                        .is_some_and(|s| s.secret_item.is_some())
                        || !matches!(self.status(&id), Status::Stopped);
                    if active_inst {
                        out.push((old.id.clone(), CompanionScope::PerInstance));
                    }
                }
            }
        }
        out
    }

    async fn record_removed_companion_stops(
        &self,
        who: &Caller,
        store: &str,
        plugin: &str,
        stops: Vec<(String, CompanionScope)>,
    ) {
        for (comp_id, scope) in stops {
            companion::record_lifecycle_metric(plugin, &comp_id, "stop", "ok");
            self.audit(
                &who.ws,
                &who.me,
                audit::PluginAuditEvent::CompanionStop(audit::CompanionStopDetail {
                    plugin: plugin.to_owned(),
                    store: store.to_owned(),
                    companion: comp_id,
                    scope: companion::scope_code(scope).to_owned(),
                    reason: audit::StopReason::Removed,
                }),
            )
            .await;
        }
    }

    async fn provision_missing_zero_field_companions(
        &self,
        who: &Caller,
        store: &str,
        plugin: &str,
        target_ver: &PluginVersion,
        active: &[Instance],
    ) -> Result<Vec<ProvisionedCompanion>, Refused> {
        if active.is_empty() {
            return Ok(Vec::new());
        }
        let Some(comp) = &target_ver.companion else {
            return Ok(Vec::new());
        };
        if comp.config.iter().any(|f| f.required) {
            return Ok(Vec::new());
        }
        let mut provisioned = Vec::new();
        match comp.scope {
            CompanionScope::Shared => {
                let ddir = self.daemon_dir(store, plugin);
                let existing = self.companion_state(&ddir);
                if existing.as_ref().is_none_or(|s| s.secret_item.is_none()) {
                    let runner_id = companion::shared_runner_id(store, plugin);
                    let (st, _) = self
                        .provision_companion_state(
                            who,
                            store,
                            plugin,
                            comp,
                            "daemons",
                            &ddir,
                            runner_id.clone(),
                            BTreeMap::new(),
                        )
                        .await?;
                    provisioned.push(ProvisionedCompanion {
                        runner_id,
                        root_subdir: "daemons",
                        dir: ddir,
                        prev_state: existing,
                        ws: who.ws.clone(),
                        actor: who.me.clone(),
                        secret_item: st.secret_item.expect("provisioned state has secret_item"),
                    });
                }
            }
            CompanionScope::PerInstance => {
                for i in active {
                    let cdir = self.instance_companion_dir(&i.id);
                    let existing = self.companion_state(&cdir);
                    if existing.as_ref().is_none_or(|s| s.secret_item.is_none()) {
                        let runner_id = companion::instance_runner_id(&i.id);
                        match self
                            .provision_companion_state(
                                who,
                                store,
                                plugin,
                                comp,
                                "instances",
                                &cdir,
                                runner_id.clone(),
                                BTreeMap::new(),
                            )
                            .await
                        {
                            Ok((st, _)) => provisioned.push(ProvisionedCompanion {
                                runner_id,
                                root_subdir: "instances",
                                dir: cdir,
                                prev_state: existing,
                                ws: who.ws.clone(),
                                actor: who.me.clone(),
                                secret_item: st
                                    .secret_item
                                    .expect("provisioned state has secret_item"),
                            }),
                            Err(e) => {
                                self.revert_provisioned_companions(provisioned).await;
                                return Err(e);
                            }
                        }
                    }
                }
            }
        }
        Ok(provisioned)
    }

    async fn revert_provisioned_companions(&self, provisioned: Vec<ProvisionedCompanion>) {
        for p in provisioned {
            // Stop any candidate companion process that may have already started BEFORE destroying
            // its Vault secret or deleting `daemon.json`, so no orphan supervisor keeps running or
            // triggers spurious crash alerts against a deleted secret item.
            self.0.runner.stop(&p.runner_id).await;
            if let Some(ep) = self.take_companion_endpoint(&p.runner_id) {
                #[cfg(unix)]
                if let RuntimeEndpoint::UnixSocket(path) = ep {
                    companion::unlink_stale_socket(&path);
                }
            }
            if let Err(e) = self
                .destroy_secret_item(&p.ws, &p.actor, &p.secret_item)
                .await
            {
                tracing::warn!(
                    item = %p.secret_item,
                    "auto-provisioned companion secret not destroyed during rollback: {e:#}"
                );
            }
            let file = p.dir.join(companion::COMPANION_STATE_FILE);
            match p.prev_state {
                Some(prev) => {
                    let _ = self.write_private_in_tree(p.root_subdir, &file, &prev);
                }
                None => {
                    let _ = std::fs::remove_file(&file);
                }
            }
        }
    }

    async fn restart_companions_for_version(
        &self,
        store: &str,
        plugin: &str,
        ver: &PluginVersion,
        active: &[Instance],
        within: Duration,
        committed: Option<Arc<AtomicBool>>,
    ) -> Result<(Option<String>, Vec<RealignedCompanion>), (String, String)> {
        let shared_id = companion::shared_runner_id(store, plugin);
        let Some(comp) = &ver.companion else {
            self.0.runner.stop(&shared_id).await;
            for i in active {
                self.0
                    .runner
                    .stop(&companion::instance_runner_id(&i.id))
                    .await;
            }
            return Ok((None, Vec::new()));
        };
        let candidate_ver = committed
            .as_ref()
            .map(|_| (ver.version.clone(), comp.entry.clone()));
        let mut realigned = Vec::new();
        match comp.scope {
            CompanionScope::Shared => {
                // Stop any opposite-scope (per-instance) companions from a previous version.
                for i in active {
                    self.0
                        .runner
                        .stop(&companion::instance_runner_id(&i.id))
                        .await;
                }
                let ddir = self.daemon_dir(store, plugin);
                match self.build_realigned_companion_state(&ddir, comp) {
                    Ok(Some(st)) => {
                        if committed.is_none()
                            && let Err(e) = self.write_private_in_tree(
                                "daemons",
                                &ddir.join(companion::COMPANION_STATE_FILE),
                                &st,
                            )
                        {
                            return Err((
                                shared_id,
                                format!("companion state persist failed: {e}"),
                            ));
                        }
                        self.start_and_probe_companion(
                            &st,
                            ddir.clone(),
                            comp,
                            within,
                            true,
                            candidate_ver,
                            committed.clone(),
                        )
                        .await
                        .map_err(|detail| (st.id.clone(), detail))?;
                        if committed.is_some() {
                            realigned.push(RealignedCompanion {
                                root_subdir: "daemons",
                                dir: ddir,
                                state: st,
                            });
                        }
                        Ok((Some(comp.id.clone()), realigned))
                    }
                    Ok(None) => Ok((None, Vec::new())),
                    Err(e) => Err((shared_id, format!("companion state realign failed: {e:?}"))),
                }
            }
            CompanionScope::PerInstance => {
                // Stop any opposite-scope (shared) companion from a previous version.
                self.0.runner.stop(&shared_id).await;
                let mut started_any = false;
                for i in active {
                    let ddir = self.instance_companion_dir(&i.id);
                    match self.build_realigned_companion_state(&ddir, comp) {
                        Ok(Some(st)) => {
                            if committed.is_none()
                                && let Err(e) = self.write_private_in_tree(
                                    "instances",
                                    &ddir.join(companion::COMPANION_STATE_FILE),
                                    &st,
                                )
                            {
                                return Err((
                                    companion::instance_runner_id(&i.id),
                                    format!("per-instance companion state persist failed: {e}"),
                                ));
                            }
                            self.start_and_probe_companion(
                                &st,
                                ddir.clone(),
                                comp,
                                within,
                                true,
                                candidate_ver.clone(),
                                committed.clone(),
                            )
                            .await
                            .map_err(|detail| (st.id.clone(), detail))?;
                            if committed.is_some() {
                                realigned.push(RealignedCompanion {
                                    root_subdir: "instances",
                                    dir: ddir,
                                    state: st,
                                });
                            }
                            started_any = true;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            return Err((
                                companion::instance_runner_id(&i.id),
                                format!("per-instance companion state realign failed: {e:?}"),
                            ));
                        }
                    }
                }
                Ok((started_any.then(|| comp.id.clone()), realigned))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn build_companion_candidate(
        &self,
        who: &Caller,
        store: &str,
        plugin: &str,
        comp: &CompanionSpec,
        runner_id: String,
        values: BTreeMap<String, Zeroizing<String>>,
        existing: Option<&CompanionState>,
    ) -> Result<CompanionState, Refused> {
        let checked = Self::check_values(&comp.config, values)?;
        self.build_companion_candidate_checked(
            who, store, plugin, comp, runner_id, checked, existing,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn build_companion_candidate_checked(
        &self,
        who: &Caller,
        store: &str,
        plugin: &str,
        comp: &CompanionSpec,
        runner_id: String,
        checked: CheckedValues,
        existing: Option<&CompanionState>,
    ) -> Result<CompanionState, Refused> {
        let (listen, socket) =
            companion::allocate_persisted_listen(&self.0.home, &runner_id, &comp.health)?;
        let token = Zeroizing::new(format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        ));
        let mut vault_fields: Vec<(String, Zeroizing<String>)> =
            Vec::with_capacity(checked.secrets.len() + 1);
        vault_fields.push((companion::VAULT_COMPANION_TOKEN_KEY.to_string(), token));
        for (k, v) in checked.secrets {
            vault_fields.push((k, v));
        }
        let vault = self.0.vault.clone();
        let ws = who.ws.clone();
        let me = who.me.clone();
        let title = format!("{}{plugin}", companion::DAEMON_VAULT_TITLE_PREFIX);
        let secret_item = tokio::task::spawn_blocking(move || {
            vault.create_credential(&ws, &me, &title, None, vault_fields)
        })
        .await
        .map_err(|e| Refused::Rule(500, format!("vault task failed: {e}")))?
        .map_err(|e| Refused::Connection(Box::new(e)))?;

        Ok(CompanionState {
            id: runner_id,
            store: store.to_owned(),
            plugin: plugin.to_owned(),
            companion: comp.id.clone(),
            scope: comp.scope,
            ws: who.ws.clone(),
            me: who.me.clone(),
            listen,
            socket,
            config: checked.plain,
            secret_item: Some(secret_item),
            backup_data: comp.backup_data,
            created: existing.map_or_else(now, |e| e.created),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn provision_companion_state(
        &self,
        who: &Caller,
        store: &str,
        plugin: &str,
        comp: &CompanionSpec,
        root_subdir: &str,
        dir: &Path,
        runner_id: String,
        values: BTreeMap<String, Zeroizing<String>>,
    ) -> Result<(CompanionState, Option<CompanionState>), Refused> {
        let checked = Self::check_values(&comp.config, values)?;
        self.provision_companion_state_checked(
            who,
            store,
            plugin,
            comp,
            root_subdir,
            dir,
            runner_id,
            checked,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn provision_companion_state_checked(
        &self,
        who: &Caller,
        store: &str,
        plugin: &str,
        comp: &CompanionSpec,
        root_subdir: &str,
        dir: &Path,
        runner_id: String,
        checked: CheckedValues,
    ) -> Result<(CompanionState, Option<CompanionState>), Refused> {
        let existing = self.companion_state(dir);
        let state = self
            .build_companion_candidate_checked(
                who,
                store,
                plugin,
                comp,
                runner_id,
                checked,
                existing.as_ref(),
            )
            .await?;
        let secret_item = state
            .secret_item
            .clone()
            .expect("candidate companion always has a vault secret item");
        if let Err(e) = self.write_private_in_tree(
            root_subdir,
            &dir.join(companion::COMPANION_STATE_FILE),
            &state,
        ) {
            let _ = self
                .destroy_secret_item(&who.ws, &who.me, &secret_item)
                .await;
            return Err(e.into());
        }
        Ok((state, existing))
    }

    /// Configures (or reconfigures) and starts a plugin's shared bundled companion daemon.
    /// Owner-only: secrets go exclusively to the system Vault; persistent `data/` stays intact.
    /// Probes the new candidate process BEFORE committing `daemon.json` or destroying the previous
    /// Vault secret, restoring the previous companion intact on failure.
    pub async fn configure_companion(
        &self,
        who: &Caller,
        store: &str,
        plugin: &str,
        values: BTreeMap<String, Zeroizing<String>>,
    ) -> Result<Value, Refused> {
        let _g = self.0.change.lock().await;
        let done = self
            .installed(store, plugin)
            .ok_or_else(|| Refused::NotFound(steve_i18n::t!("hub.plugins.not_installed")))?;
        if done
            .current
            .version
            .unsupported(&done.current.plugin.kind, self.hub_version())
            .is_some()
        {
            return Err(Refused::rule(steve_i18n::t!("hub.plugins.needs_newer")));
        }
        let comp = done
            .current
            .version
            .companion
            .as_ref()
            .ok_or_else(|| Refused::rule(steve_i18n::t!("hub.plugins.no_companion")))?;
        if comp.scope != CompanionScope::Shared {
            return Err(Refused::rule(steve_i18n::t!(
                "hub.plugins.companion_per_instance"
            )));
        }
        let ddir = self.daemon_dir(store, plugin);
        let runner_id = companion::shared_runner_id(store, plugin);
        let prev_state = self.companion_state(&ddir);
        let prev_had_active_config = prev_state.as_ref().is_some_and(|s| s.secret_item.is_some());
        let prev_was_running = matches!(
            self.status(&runner_id),
            Status::Running { .. } | Status::Starting
        );

        let candidate = self
            .build_companion_candidate(
                who,
                store,
                plugin,
                comp,
                runner_id,
                values,
                prev_state.as_ref(),
            )
            .await?;
        let new_secret_item = candidate
            .secret_item
            .clone()
            .expect("candidate companion always has a vault secret item");
        let committed = Arc::new(AtomicBool::new(false));

        if let Err(detail) = self
            .start_and_probe_companion(
                &candidate,
                ddir.clone(),
                comp,
                self.0.companion_ready_within,
                true,
                None,
                Some(committed.clone()),
            )
            .await
        {
            self.0.runner.stop(&candidate.id).await;
            if let Err(e) = self
                .destroy_secret_item(&who.ws, &who.me, &new_secret_item)
                .await
            {
                tracing::warn!(
                    item = %new_secret_item,
                    "failed candidate companion vault secret not destroyed: {e:#}"
                );
            }
            if prev_had_active_config
                && prev_was_running
                && let Some(prev) = prev_state.as_ref()
            {
                if let Err(restore_err) = self
                    .start_and_probe_companion(
                        prev,
                        ddir.clone(),
                        comp,
                        self.0.companion_ready_within,
                        true,
                        None,
                        None,
                    )
                    .await
                {
                    tracing::warn!(
                        store,
                        plugin,
                        "previous companion did not recover after failed reconfigure: {restore_err}"
                    );
                } else if matches!(comp.health, index::CompanionHealth::Http { .. }) {
                    for i in self.instances() {
                        if i.store == store && i.plugin == plugin && i.connection.is_some() {
                            self.0.runner.restart(self.spec(&i)).await;
                        }
                    }
                }
            }
            companion::record_lifecycle_metric(plugin, &comp.id, "configure", "error");
            return Err(Refused::Rule(
                502,
                steve_i18n::t!("hub.plugins.companion_not_started", detail = detail),
            ));
        }

        if let Err(e) = self.write_private_in_tree(
            "daemons",
            &ddir.join(companion::COMPANION_STATE_FILE),
            &candidate,
        ) {
            self.0.runner.stop(&candidate.id).await;
            let _ = self
                .destroy_secret_item(&who.ws, &who.me, &new_secret_item)
                .await;
            if prev_had_active_config
                && prev_was_running
                && let Some(prev) = prev_state.as_ref()
            {
                if self
                    .start_and_probe_companion(
                        prev,
                        ddir.clone(),
                        comp,
                        self.0.companion_ready_within,
                        true,
                        None,
                        None,
                    )
                    .await
                    .is_ok()
                    && matches!(comp.health, index::CompanionHealth::Http { .. })
                {
                    for i in self.instances() {
                        if i.store == store && i.plugin == plugin && i.connection.is_some() {
                            self.0.runner.restart(self.spec(&i)).await;
                        }
                    }
                }
            }
            companion::record_lifecycle_metric(plugin, &comp.id, "configure", "error");
            return Err(e.into());
        }
        committed.store(true, Ordering::Release);

        // Destroy the old Vault secret ONLY after the new candidate is running and committed,
        // using `prev.ws` (NOT `&who.ws`) so cross-workspace reconfigurations never leak secrets.
        if let Some(prev) = prev_state.as_ref()
            && let Some(old_item) = prev.secret_item.as_deref()
            && let Err(e) = self.destroy_secret_item(&prev.ws, &who.me, old_item).await
        {
            tracing::warn!(
                item = %old_item,
                ws = %prev.ws,
                "previous companion vault secret not destroyed after reconfigure: {e:#}"
            );
        }

        for i in self.instances() {
            if i.store == store && i.plugin == plugin && i.connection.is_some() {
                self.0.runner.restart(self.spec(&i)).await;
            }
        }
        companion::record_lifecycle_metric(plugin, &comp.id, "configure", "ok");
        self.audit(
            &who.ws,
            &who.me,
            audit::PluginAuditEvent::CompanionStart(audit::CompanionStartDetail {
                plugin: plugin.to_owned(),
                store: store.to_owned(),
                companion: candidate.companion.clone(),
                scope: companion::scope_code(candidate.scope).to_owned(),
                version: done.current.version.version,
            }),
        )
        .await;
        Ok(json!({
            "id": candidate.companion,
            "scope": companion::scope_code(candidate.scope),
            "configured": true,
            "config": comp.config,
            "status": self.status(&candidate.id),
            "endpoint": self.companion_endpoint_url_for(&candidate),
        }))
    }

    fn companion_state_for_scope(
        &self,
        inst: &Instance,
        scope: CompanionScope,
    ) -> Option<CompanionState> {
        match scope {
            CompanionScope::Shared => self.shared_companion_state(&inst.store, &inst.plugin),
            CompanionScope::PerInstance => {
                self.companion_state(&self.instance_companion_dir(&inst.id))
            }
        }
    }

    #[cfg(test)]
    fn prepare_secrets(&self, fallback: &Instance) -> Result<run::PreparedSecrets> {
        self.prepare_secrets_for(fallback, None, None)
    }

    fn prepare_secrets_for(
        &self,
        fallback: &Instance,
        candidate: Option<&PluginVersion>,
        committed: Option<&AtomicBool>,
    ) -> Result<run::PreparedSecrets> {
        let cur = self
            .instance(&fallback.id)
            .unwrap_or_else(|| fallback.clone());
        let res = (|| -> Result<run::PreparedSecrets> {
            let companion_scope = match candidate
                .filter(|_| committed.is_none_or(|flag| !flag.load(Ordering::Acquire)))
            {
                Some(ver) => ver.companion.as_ref().map(|c| c.scope),
                None => self
                    .installed(&cur.store, &cur.plugin)
                    .and_then(|done| done.current.version.companion.map(|c| c.scope)),
            };
            let companion_token = if let Some(scope) = companion_scope {
                let cstate = self.companion_state_for_scope(&cur, scope).ok_or_else(|| {
                    anyhow!(
                        "plugin {}/{} requires a configured companion daemon",
                        cur.store,
                        cur.plugin
                    )
                })?;
                Some(self.read_companion_token(&cstate, &cur.id)?)
            } else {
                None
            };
            self.0
                .vault
                .with_credential(
                    &cur.ws,
                    &cur.secret_item,
                    &cur.id,
                    PLUGIN_START_SECRET_PURPOSE,
                    |cred| -> Result<run::PreparedSecrets> {
                        let mut merged: BTreeMap<&str, &str> = BTreeMap::new();
                        for (k, v) in &cur.config {
                            merged.insert(k.as_str(), v.as_str());
                        }
                        for label in cred.labels() {
                            if label == VAULT_INSTANCE_MARKER_KEY {
                                continue;
                            }
                            if let Some(val) = cred.text(label) {
                                merged.insert(label, val);
                            }
                        }
                        let mut config_json =
                            Zeroizing::new(Vec::with_capacity(INITIAL_SECRET_JSON_CAPACITY));
                        serde_json::to_writer(&mut *config_json, &merged)?;
                        Ok(run::PreparedSecrets {
                            config_json,
                            token: None,
                            companion_token,
                        })
                    },
                )
                .map_err(|e| anyhow!("plugin vault secret unavailable: {e}"))?
        })();
        let outcome = if res.is_ok() { "ok" } else { "error" };
        metrics::counter!(
            "steve_plugin_secret_inject_total",
            "plugin" => cur.plugin,
            "outcome" => outcome
        )
        .increment(1);
        res
    }

    fn spec(&self, i: &Instance) -> Spec {
        self.build_spec(i, None, None)
    }

    fn spec_for_candidate(
        &self,
        i: &Instance,
        candidate: PluginVersion,
        committed: Arc<AtomicBool>,
    ) -> Spec {
        self.build_spec(i, Some(candidate), Some(committed))
    }

    fn set_plugin_socket(&self, id: &str, path: PathBuf) -> u64 {
        let epoch = self.0.plugin_socket_gen.fetch_add(1, Ordering::AcqRel);
        self.0
            .plugin_sockets
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_owned(), (epoch, path));
        epoch
    }

    #[cfg(unix)]
    fn live_plugin_socket(&self, id: &str) -> Option<PathBuf> {
        self.0
            .plugin_sockets
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .map(|(_, path)| path.clone())
    }

    /// Persists a fallback Unix socket path into `instance.json` and the bound connection's Vault
    /// credential (`socket_path`) so `reconcile`, `upgrade`, `rollback`, and `ExtWsHook` never
    /// stay pinned to a stale path after `STEVE_HOME` relocation or `$TMPDIR` rotation (S5).
    #[cfg(unix)]
    fn persist_fallback_socket(&self, id: &str, new_socket: &str) {
        let Some(mut cur) = self.instance(id) else {
            return;
        };
        if cur.socket == new_socket {
            return;
        }
        let old_socket = std::mem::replace(&mut cur.socket, new_socket.to_owned());
        let dir = self.instance_dir(&cur.id);
        if let Err(err) = self.write_private_in_tree("instances", &dir.join("instance.json"), &cur)
        {
            tracing::warn!(
                instance = %cur.id,
                old = %old_socket,
                new = %new_socket,
                "plugin fallback socket not persisted to instance.json: {err}"
            );
            return;
        }
        let Some(conn_id) = cur.connection.as_deref() else {
            return;
        };
        let cred_item = self
            .0
            .store
            .read(|r| steve_store::Connections(r).get(conn_id))
            .ok()
            .flatten()
            .filter(|rc| rc.workspace_id == cur.ws)
            .and_then(|rc| rc.credential_item);
        if let Some(item_id) = cred_item {
            let sock_key = steve_channels::adapters::ext_ws::SOCK;
            let update_res = self
                .0
                .vault
                .with_credential_unlogged(&cur.ws, &item_id, |cred| {
                    let mut fields: Vec<(String, Zeroizing<String>)> = cred
                        .labels()
                        .filter(|l| *l != sock_key)
                        .filter_map(|l| {
                            cred.text(l)
                                .map(|v| (l.to_owned(), Zeroizing::new(v.to_owned())))
                        })
                        .collect();
                    fields.push((sock_key.to_string(), Zeroizing::new(new_socket.to_owned())));
                    fields
                })
                .and_then(|fields| {
                    self.0
                        .vault
                        .replace_credential(&cur.ws, &cur.me, &item_id, fields)
                });
            if let Err(err) = update_res {
                tracing::warn!(
                    instance = %cur.id,
                    connection = conn_id,
                    "plugin fallback socket not persisted to Vault credential: {err}"
                );
            } else {
                let _ = self.0.store.write(|w| {
                    w.emit(steve_types::ChannelsEvent::Connection {
                        id: conn_id.to_owned().into(),
                        ws: cur.ws.clone().into(),
                    });
                    Ok::<_, steve_store::StoreError>(())
                });
            }
        }
        tracing::info!(
            instance = %cur.id,
            connection = conn_id,
            old = %old_socket,
            new = %new_socket,
            "persisted fallback plugin socket path to instance.json and Vault"
        );
    }

    fn take_plugin_socket(&self, id: &str) -> Option<PathBuf> {
        self.0
            .plugin_sockets
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
            .map(|(_, path)| path)
    }

    fn take_plugin_socket_if_gen(&self, id: &str, expected_gen: u64) -> Option<PathBuf> {
        let mut guard = self
            .0
            .plugin_sockets
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if guard.get(id).is_some_and(|(g, _)| *g == expected_gen) {
            guard.remove(id).map(|(_, path)| path)
        } else {
            None
        }
    }

    fn build_spec(
        &self,
        i: &Instance,
        candidate: Option<PluginVersion>,
        committed: Option<Arc<AtomicBool>>,
    ) -> Spec {
        self.record_instance_secret(i);
        let this = self.clone();
        let (store, plugin) = (i.store.clone(), i.plugin.clone());
        let env_plugins = self.clone();
        let env_inst = i.clone();
        let env_candidate = candidate.clone();
        let env_committed = committed.clone();
        let exe_candidate = candidate.clone();
        let exe_committed = committed.clone();
        let secret_plugins = self.clone();
        let secret_inst = i.clone();
        let secret_candidate = candidate;
        let secret_committed = committed;
        let crash_plugins = self.clone();
        let crash_instance = i.id.clone();
        let crash_store = i.store.clone();
        let crash_plugin = i.plugin.clone();
        let crash_ws = i.ws.clone();
        let crash_conn_fallback = i.connection.clone();
        let on_crash_alert = Arc::new(move |alert: run::CrashAlert| {
            let plugins = crash_plugins.clone();
            let ws = crash_ws.clone();
            let connection = plugins
                .instance(&crash_instance)
                .and_then(|cur| cur.connection)
                .or_else(|| crash_conn_fallback.clone());
            let event = audit::PluginAuditEvent::InstanceCrash(audit::InstanceCrashDetail {
                plugin: crash_plugin.clone(),
                store: crash_store.clone(),
                instance: crash_instance.clone(),
                connection,
                consecutive_failures: alert.consecutive_failures,
                error: audit::bound_error(&alert.error),
            });
            tokio::spawn(async move {
                plugins.audit(&ws, audit::HUB_ACTOR, event).await;
            });
        });
        let listen_plugins = self.clone();
        let listen_id = i.id.clone();
        let listen_socket = i.socket.clone();
        let listen_gen = Arc::new(AtomicU64::new(0));
        let stop_plugins = self.clone();
        let stop_id = i.id.clone();
        let stop_gen = listen_gen.clone();
        let on_stop = Arc::new(move || {
            let epoch = stop_gen.load(Ordering::Acquire);
            if epoch != 0
                && let Some(path) = stop_plugins.take_plugin_socket_if_gen(&stop_id, epoch)
            {
                #[cfg(unix)]
                companion::unlink_stale_socket(&path);
            }
        });
        Spec {
            id: i.id.clone(),
            role: Role::Plugin,
            plugin: i.plugin.clone(),
            companion: None,
            dir: self.instance_dir(&i.id),
            listen: Arc::new(move || {
                #[cfg(unix)]
                {
                    let cur_sock = listen_plugins
                        .instance(&listen_id)
                        .map(|cur| cur.socket)
                        .unwrap_or_else(|| listen_socket.clone());
                    let path = companion::prepare_plugin_socket(
                        &listen_plugins.0.home,
                        &listen_id,
                        &cur_sock,
                    )?;
                    let sock_str = path.display().to_string();
                    if sock_str != cur_sock {
                        listen_plugins.persist_fallback_socket(&listen_id, &sock_str);
                    }
                    let epoch = listen_plugins.set_plugin_socket(&listen_id, path);
                    listen_gen.store(epoch, Ordering::Release);
                    Ok(sock_str)
                }
                #[cfg(not(unix))]
                {
                    let _ = (&listen_plugins, &listen_id, &listen_socket, &listen_gen);
                    anyhow::bail!("channel.v2 Unix socket plugins require Unix")
                }
            }),
            args: Vec::new(),
            extra_env: Arc::new(move || {
                let cur = env_plugins
                    .instance(&env_inst.id)
                    .unwrap_or_else(|| env_inst.clone());
                let companion_scope = match env_candidate.as_ref().filter(|_| {
                    env_committed
                        .as_deref()
                        .is_none_or(|f| !f.load(Ordering::Acquire))
                }) {
                    Some(ver) => ver.companion.as_ref().map(|c| c.scope),
                    None => env_plugins
                        .installed(&cur.store, &cur.plugin)
                        .and_then(|done| done.current.version.companion.map(|c| c.scope)),
                };
                if let Some(scope) = companion_scope {
                    let cstate = env_plugins
                        .companion_state_for_scope(&cur, scope)
                        .ok_or_else(|| {
                            anyhow!(
                                "plugin {}/{} requires a configured companion daemon",
                                cur.store,
                                cur.plugin
                            )
                        })?;
                    let endpoint =
                        env_plugins
                            .companion_endpoint_url_for(&cstate)
                            .ok_or_else(|| {
                                anyhow!("companion daemon {} has no active endpoint yet", cstate.id)
                            })?;
                    env_plugins.set_instance_companion_endpoint(&cur.id, Some(endpoint.clone()));
                    return Ok(vec![(
                        "STEVE_PLUGIN_COMPANION_ENDPOINT".to_string(),
                        endpoint,
                    )]);
                }
                env_plugins.set_instance_companion_endpoint(&cur.id, None);
                Ok(Vec::new())
            }),
            exe: Box::new(move || {
                if let Some(ver) = exe_candidate.as_ref().filter(|_| {
                    exe_committed
                        .as_deref()
                        .is_none_or(|f| !f.load(Ordering::Acquire))
                }) {
                    return Ok(this
                        .plugin_dir(&store, &plugin)
                        .join(&ver.version)
                        .join(&ver.entry));
                }
                let done = this
                    .installed(&store, &plugin)
                    .ok_or_else(|| anyhow!("{store}/{plugin} is not installed"))?;
                Ok(this
                    .plugin_dir(&store, &plugin)
                    .join(&done.current.version.version)
                    .join(&done.current.version.entry))
            }),
            secrets: Arc::new(move || {
                secret_plugins.prepare_secrets_for(
                    &secret_inst,
                    secret_candidate.as_ref(),
                    secret_committed.as_deref(),
                )
            }),
            on_crash_alert: Some(on_crash_alert),
            on_stop: Some(on_stop),
            owned_procs_dir: self.owned_procs_dir(),
        }
    }

    async fn destroy_secret_item(&self, ws: &str, actor: &str, item_id: &str) -> Result<()> {
        let store = self.0.store.clone();
        let vault = self.0.vault.clone();
        let ws = ws.to_owned();
        let actor = actor.to_owned();
        let item = item_id.to_owned();
        tokio::task::spawn_blocking(move || {
            store.write(|tx| vault.destroy_item(tx, &ws, &actor, &item))
        })
        .await
        .map_err(|e| anyhow!("plugin vault secret cleanup task failed: {e}"))?
        .map_err(|e| anyhow!("plugin vault secret not destroyed: {e}"))?;
        Ok(())
    }

    async fn drop_instance(&self, id: &str) -> Result<()> {
        self.drop_instance_with(id, |ws, actor, item| async move {
            self.destroy_secret_item(&ws, &actor, &item).await
        })
        .await
    }

    async fn drop_instance_with<F, Fut>(&self, id: &str, mut destroy: F) -> Result<()>
    where
        F: FnMut(String, String, String) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let inst = self.instance(id);
        let inst_comp = self.companion_state(&self.instance_companion_dir(id));
        let comp_runner_id = companion::instance_runner_id(id);
        self.0.runner.stop(id).await;
        self.0.runner.stop(&comp_runner_id).await;
        self.set_instance_companion_endpoint(id, None);
        self.take_companion_endpoint(&comp_runner_id);
        let live_sock = self.take_plugin_socket(id);
        #[cfg(unix)]
        {
            if let Some(path) = live_sock {
                companion::unlink_stale_socket(&path);
            }
            if let Some(inst) = &inst
                && !inst.socket.is_empty()
            {
                companion::unlink_stale_socket(Path::new(&inst.socket));
            }
            if let Some(comp) = &inst_comp
                && comp.socket.is_some()
                && !comp.listen.is_empty()
            {
                companion::unlink_stale_socket(Path::new(&comp.listen));
            }
        }
        #[cfg(not(unix))]
        let _ = live_sock;
        let mut first_err: Option<anyhow::Error> = None;
        if let Some(inst) = inst
            && let Err(e) = destroy(inst.ws, inst.me, inst.secret_item.clone()).await
        {
            tracing::warn!(
                instance = id,
                item = %inst.secret_item,
                "plugin vault secret not destroyed; keeping instance.json for retry: {e:#}"
            );
            first_err = Some(e);
        }
        if let Some(comp) = inst_comp
            && let Some(item_id) = comp.secret_item
            && let Err(e) = destroy(comp.ws, comp.me, item_id.clone()).await
        {
            tracing::warn!(
                instance = id,
                item = %item_id,
                "per-instance companion vault secret not destroyed; keeping instance.json for retry: {e:#}"
            );
            if first_err.is_none() {
                first_err = Some(e);
            }
        }
        // Only forget in-memory secrets and remove `instances/<id>` once Vault secrets are
        // destroyed so a transient Vault/DB error keeps `instance.json` on disk for retry.
        if let Some(e) = first_err {
            return Err(e);
        }
        self.forget_instance_secret(id);
        if let Err(e) = remove_dir_tree(&self.instance_dir(id))
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(instance = id, "plugin instance not removed: {e}");
            return Err(e.into());
        }
        Ok(())
    }

    async fn replace_connection_instances(
        &self,
        who: &Caller,
        keep_instance_id: &str,
        connection_id: &str,
    ) {
        for mut other in self.instances() {
            if other.id != keep_instance_id && other.connection.as_deref() == Some(connection_id) {
                let inst_comp = self.companion_state(&self.instance_companion_dir(&other.id));
                if self.drop_instance(&other.id).await.is_err() {
                    // Vault cleanup failed: detach from the active connection and backdate
                    // `created` so `reconcile` never restarts this stale instance and retries
                    // Vault destruction on the very next pass.
                    self.forget_instance_secret(&other.id);
                    other.connection = None;
                    other.created = 0;
                    if let Err(e) = self.write_private_in_tree(
                        "instances",
                        &self.instance_dir(&other.id).join("instance.json"),
                        &other,
                    ) {
                        tracing::warn!(
                            instance = %other.id,
                            "replaced plugin instance could not be marked orphan for retry: {e}"
                        );
                    }
                    continue;
                }
                if let Some(comp) = inst_comp {
                    companion::record_lifecycle_metric(
                        &other.plugin,
                        &comp.companion,
                        "stop",
                        "ok",
                    );
                    self.audit(
                        &who.ws,
                        &who.me,
                        audit::PluginAuditEvent::CompanionStop(audit::CompanionStopDetail {
                            plugin: other.plugin.clone(),
                            store: other.store.clone(),
                            companion: comp.companion,
                            scope: companion::scope_code(comp.scope).to_owned(),
                            reason: audit::StopReason::Replaced,
                        }),
                    )
                    .await;
                }
                self.audit(
                    &who.ws,
                    &who.me,
                    audit::PluginAuditEvent::InstanceStop(audit::InstanceStopDetail {
                        plugin: other.plugin,
                        store: other.store,
                        instance: other.id,
                        connection: other.connection,
                        reason: audit::StopReason::Replaced,
                    }),
                )
                .await;
            }
        }
    }

    /// Connection disconnect hook: destroys the instance's system-vault secrets (and any
    /// per-instance companion secrets) inside the same database transaction that removes the
    /// connection row, using the in-memory connection index so no filesystem scan occurs while
    /// holding SQLite's write lock.
    pub fn usage_hook(&self) -> Arc<dyn steve_modules::accounts::connections::ConnectionUsage> {
        struct PluginUsage(Plugins);

        impl steve_modules::accounts::connections::ConnectionUsage for PluginUsage {
            fn usage(
                &self,
                _store: &steve_store::Store,
                _ws: &str,
                _connection_id: &str,
            ) -> steve_modules::vault::VaultResult<steve_modules::accounts::connections::Usage>
            {
                Ok(steve_modules::accounts::connections::Usage::default())
            }

            fn on_disconnect(
                &self,
                tx: &mut steve_store::W<'_>,
                ws: &str,
                connection_id: &str,
            ) -> steve_modules::vault::VaultResult<()> {
                for secret in self.0.conn_secrets_for(ws, connection_id) {
                    self.0
                        .0
                        .vault
                        .destroy_item(tx, &secret.ws, &secret.me, &secret.item_id)?;
                }
                Ok(())
            }
        }

        Arc::new(PluginUsage(self.clone()))
    }

    /// The settings as the plugin's installed version asks for them, split into non-secret values
    /// (persisted in `instance.json`) and secret values (stored encrypted in the system Vault).
    fn check_values(
        fields: &[Field],
        mut values: BTreeMap<String, Zeroizing<String>>,
    ) -> Result<CheckedValues, Refused> {
        let mut plain = BTreeMap::new();
        let mut secrets = BTreeMap::new();
        let mut wrong = Vec::new();
        for f in fields {
            let raw = values.remove(&f.key).unwrap_or_default();
            let v = raw.trim();
            if v.len() > MAX_VALUE_BYTES || (v.is_empty() && f.required) {
                wrong.push(f.key.clone());
            } else if !v.is_empty() {
                if f.secret {
                    secrets.insert(f.key.clone(), Zeroizing::new(v.to_string()));
                } else {
                    plain.insert(f.key.clone(), v.to_string());
                }
            }
        }
        wrong.extend(values.into_keys());
        if wrong.is_empty() {
            Ok(CheckedValues { plain, secrets })
        } else {
            Err(Refused::rule(steve_i18n::t!(
                "hub.plugins.settings_wrong",
                fields = wrong.join(", ")
            )))
        }
    }

    /// Connects an installed provider plugin for `who`: secrets are stored in the system Vault and
    /// handed to the process via read-only pipes in memory (never written to disk). Ensures any
    /// bundled companion daemon is configured (Owner-only for shared companions) and healthy
    /// before starting the plugin instance. Anything that fails takes the instance (and any
    /// per-instance companion) and its Vault secrets with it.
    #[allow(clippy::too_many_arguments)]
    pub async fn connect(
        &self,
        conns: &Connections,
        who: &Caller,
        is_owner: bool,
        store: &str,
        plugin: &str,
        identity: Option<Identity>,
        values: BTreeMap<String, Zeroizing<String>>,
        companion_values: Option<BTreeMap<String, Zeroizing<String>>>,
    ) -> Result<Value, Refused> {
        let _g = self.0.change.lock().await;
        let done = self
            .installed(store, plugin)
            .ok_or_else(|| Refused::NotFound(steve_i18n::t!("hub.plugins.not_installed")))?;
        let meta = &done.current.plugin;
        let ver = &done.current.version;
        if ver.unsupported(&meta.kind, self.hub_version()).is_some() {
            return Err(Refused::rule(steve_i18n::t!("hub.plugins.needs_newer")));
        }
        if !meta.runs() {
            return Err(Refused::rule(steve_i18n::t!("hub.plugins.not_connectable")));
        }
        let chosen_identity = identity.unwrap_or_else(|| meta.default_identity());
        if !meta.identities.contains(&chosen_identity) {
            let label = match chosen_identity {
                Identity::Self_ => "self",
                Identity::Bot => "bot",
            };
            return Err(Refused::rule(steve_i18n::t!(
                "hub.plugins.identity_unsupported",
                identity = label
            )));
        }
        let checked = Self::check_values(&ver.config, values)?;

        // Ensure bundled companion daemon readiness / validate per-instance companion config.
        let mut per_instance_companion_checked: Option<CheckedValues> = None;
        if let Some(comp) = &ver.companion {
            match comp.scope {
                CompanionScope::Shared => {
                    // Shared companions run once across the whole Hub instance and MUST be
                    // explicitly enabled/configured by the instance Owner via
                    // `PUT /api/plugins/installed/{store}/{plugin}/companion` — never
                    // auto-provisioned by a member's `connect`.
                    let ddir = self.daemon_dir(store, plugin);
                    let Some(state) = self
                        .companion_state(&ddir)
                        .filter(|s| s.secret_item.is_some())
                    else {
                        return Err(Refused::rule(steve_i18n::t!(
                            "hub.plugins.companion_not_configured"
                        )));
                    };
                    let prev_status = self.status(&state.id);
                    let was_running = matches!(prev_status, Status::Running { .. });
                    let was_stopped = matches!(prev_status, Status::Stopped);
                    if let Err(detail) = self
                        .start_and_probe_companion(
                            &state,
                            ddir,
                            comp,
                            self.0.companion_ready_within,
                            false,
                            None,
                            None,
                        )
                        .await
                    {
                        if was_stopped {
                            self.0.runner.stop(&state.id).await;
                        }
                        companion::record_lifecycle_metric(plugin, &comp.id, "start", "error");
                        tracing::warn!(
                            store,
                            plugin,
                            companion = %comp.id,
                            "shared companion failed readiness during connect: {detail}"
                        );
                        let msg = if is_owner {
                            steve_i18n::t!("hub.plugins.companion_not_started", detail = detail)
                        } else {
                            steve_i18n::t!("hub.plugins.companion_not_started_member")
                        };
                        return Err(Refused::Rule(502, msg));
                    }
                    if !was_running {
                        companion::record_lifecycle_metric(plugin, &comp.id, "start", "ok");
                        self.audit(
                            &who.ws,
                            &who.me,
                            audit::PluginAuditEvent::CompanionStart(audit::CompanionStartDetail {
                                plugin: plugin.to_owned(),
                                store: store.to_owned(),
                                companion: state.companion,
                                scope: companion::scope_code(state.scope).to_owned(),
                                version: ver.version.clone(),
                            }),
                        )
                        .await;
                    }
                }
                CompanionScope::PerInstance => {
                    let raw = companion_values.unwrap_or_default();
                    per_instance_companion_checked = Some(Self::check_values(&comp.config, raw)?);
                }
            }
        }
        let inst_id = uuid::Uuid::new_v4().simple().to_string();
        #[cfg(unix)]
        let socket_path = companion::allocate_plugin_socket_path(&self.0.home, &inst_id)?;
        #[cfg(not(unix))]
        let socket_path: PathBuf = {
            return Err(Refused::Rule(
                501,
                "channel.v2 Unix socket plugins require Unix".into(),
            ));
        };
        let mut vault_fields: Vec<(String, Zeroizing<String>)> =
            Vec::with_capacity(checked.secrets.len() + 1);
        vault_fields.push((
            VAULT_INSTANCE_MARKER_KEY.to_string(),
            Zeroizing::new(inst_id.clone()),
        ));
        for (k, v) in checked.secrets {
            vault_fields.push((k, v));
        }
        let vault = self.0.vault.clone();
        let ws = who.ws.clone();
        let me = who.me.clone();
        let title = format!("{PLUGIN_VAULT_TITLE_PREFIX}{plugin}");
        let secret_item = tokio::task::spawn_blocking(move || {
            vault.create_credential(&ws, &me, &title, None, vault_fields)
        })
        .await
        .map_err(|e| Refused::Rule(500, format!("vault task failed: {e}")))?
        .map_err(|e| Refused::Connection(Box::new(e)))?;

        let mut inst = Instance {
            id: inst_id,
            store: store.into(),
            plugin: plugin.into(),
            ws: who.ws.clone(),
            me: who.me.clone(),
            socket: socket_path.display().to_string(),
            config: checked.plain,
            secret_item: secret_item.clone(),
            connection: None,
            created: now(),
        };
        let dir = self.instance_dir(&inst.id);
        if let Err(e) = self.write_private_in_tree("instances", &dir.join("instance.json"), &inst) {
            if let Err(de) = self
                .destroy_secret_item(&inst.ws, &inst.me, &secret_item)
                .await
            {
                tracing::error!(
                    instance = %inst.id,
                    item = %secret_item,
                    "plugin vault secret orphaned after instance.json write failure: {de:#}"
                );
            } else {
                let _ = self.drop_instance(&inst.id).await;
            }
            return Err(e.into());
        }
        if let (Some(comp), Some(comp_checked)) = (&ver.companion, per_instance_companion_checked) {
            let cdir = self.instance_companion_dir(&inst.id);
            let runner_id = companion::instance_runner_id(&inst.id);
            let (cstate, _) = match self
                .provision_companion_state_checked(
                    who,
                    store,
                    plugin,
                    comp,
                    "instances",
                    &cdir,
                    runner_id,
                    comp_checked,
                )
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    if self.drop_instance(&inst.id).await.is_err() {
                        inst.created = 0;
                        let _ = self.write_private_in_tree(
                            "instances",
                            &dir.join("instance.json"),
                            &inst,
                        );
                    }
                    return Err(e);
                }
            };
            if let Err(detail) = self
                .start_and_probe_companion(
                    &cstate,
                    cdir,
                    comp,
                    self.0.companion_ready_within,
                    false,
                    None,
                    None,
                )
                .await
            {
                companion::record_lifecycle_metric(plugin, &comp.id, "start", "error");
                if self.drop_instance(&inst.id).await.is_err() {
                    inst.created = 0;
                    let _ =
                        self.write_private_in_tree("instances", &dir.join("instance.json"), &inst);
                }
                return Err(Refused::Rule(
                    502,
                    steve_i18n::t!("hub.plugins.companion_not_started", detail = detail),
                ));
            }
            companion::record_lifecycle_metric(plugin, &comp.id, "start", "ok");
            self.audit(
                &who.ws,
                &who.me,
                audit::PluginAuditEvent::CompanionStart(audit::CompanionStartDetail {
                    plugin: plugin.to_owned(),
                    store: store.to_owned(),
                    companion: cstate.companion,
                    scope: companion::scope_code(cstate.scope).to_owned(),
                    version: ver.version.clone(),
                }),
            )
            .await;
        }
        self.0.runner.ensure(self.spec(&inst));
        #[cfg(unix)]
        let ready_res = {
            let plugins = self.clone();
            let inst_id = inst.id.clone();
            self.0
                .runner
                .ready_plugin_with(
                    &inst.id,
                    move || plugins.live_plugin_socket(&inst_id),
                    plugin,
                    READY_WITHIN,
                )
                .await
        };
        #[cfg(not(unix))]
        let ready_res: Result<(), String> =
            Err("channel.v2 Unix socket plugins require Unix".into());
        #[cfg(unix)]
        if let Some(live_sock) = self.live_plugin_socket(&inst.id) {
            inst.socket = live_sock.display().to_string();
        }
        if let Err(why) = ready_res {
            let tail = run::log_tail(&dir, 5);
            if self.drop_instance(&inst.id).await.is_err() {
                inst.created = 0;
                let _ = self.write_private_in_tree("instances", &dir.join("instance.json"), &inst);
            }
            let detail = if tail.is_empty() {
                why
            } else {
                format!("{why}\n{tail}")
            };
            return Err(Refused::Rule(
                502,
                steve_i18n::t!("hub.plugins.not_started", detail = detail),
            ));
        }
        let adapter = match chosen_identity {
            Identity::Self_ => steve_channels::adapters::ext_ws::ADAPTER,
            Identity::Bot => steve_channels::adapters::ext_ws::BOT_ADAPTER,
        };
        let mut conn_config = serde_json::Map::new();
        conn_config.insert(
            steve_channels::adapters::ext_ws::PLUGIN_ID.to_string(),
            Value::String(plugin.to_string()),
        );
        if let Some(hint) = meta
            .revoke_hint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            conn_config.insert(
                steve_channels::adapters::ext_ws::REVOKE_HINT.to_string(),
                Value::String(hint.to_string()),
            );
        }
        let conn = match conns
            .connect(
                who,
                adapter,
                vec![(
                    steve_channels::adapters::ext_ws::SOCK.to_string(),
                    Zeroizing::new(inst.socket.clone()),
                )],
                Value::Object(conn_config),
                Vec::new(),
                None,
                None,
            )
            .await
        {
            Ok(c) => c,
            Err(e) => {
                if self.drop_instance(&inst.id).await.is_err() {
                    inst.created = 0;
                    let _ =
                        self.write_private_in_tree("instances", &dir.join("instance.json"), &inst);
                }
                return Err(Refused::Connection(Box::new(e)));
            }
        };
        // Record the connection binding immediately (both in memory for `on_disconnect` and on
        // disk) before replacing any prior instance for the same account.
        let conn_id = conn.connection_id;
        inst.connection = Some(conn_id.clone());
        self.record_instance_secret(&inst);
        if let Err(e) = self.write_private_in_tree("instances", &dir.join("instance.json"), &inst) {
            tracing::error!(instance = %inst.id, "plugin instance not recorded: {e}");
            let _ = conns.disconnect_with(who, &conn_id, false).await;
            let _ = self.drop_instance(&inst.id).await;
            return Err(e.into());
        }
        // the same account connected again is the same connection: the instance before it goes
        self.replace_connection_instances(who, &inst.id, &conn_id)
            .await;
        self.audit(
            &who.ws,
            &who.me,
            audit::PluginAuditEvent::InstanceStart(audit::InstanceStartDetail {
                plugin: plugin.to_owned(),
                store: store.to_owned(),
                version: ver.version.clone(),
                instance: inst.id.clone(),
                connection: conn_id.clone(),
            }),
        )
        .await;
        tracing::info!(store, plugin, connection = %conn_id, "plugin connected");
        Ok(json!({"instance": inst.id, "connection": conn_id}))
    }

    /// Running `(plugin_id, pid)` pairs across all supervised plugin and companion processes,
    /// for process resource metrics.
    pub fn running_pids(&self) -> Vec<(String, u32)> {
        self.0.runner.running_pids()
    }

    /// Every supervised child PID currently running or draining in a stop/restart transition
    /// (for HealthWatch orphan protection).
    pub fn supervised_pids(&self) -> Vec<u32> {
        self.0.runner.supervised_pids()
    }

    /// System vault handle shared by this plugin manager (used by health watch credential audits).
    pub fn vault(&self) -> steve_modules::vault::Vault {
        self.0.vault.clone()
    }

    fn sync_companion_backup_policy(
        &self,
        root_subdir: &str,
        dir: &Path,
        st: &mut CompanionState,
        comp: &CompanionSpec,
    ) {
        if st.backup_data != comp.backup_data {
            st.backup_data = comp.backup_data;
            if let Err(e) = self.write_private_in_tree(
                root_subdir,
                &dir.join(companion::COMPANION_STATE_FILE),
                st,
            ) {
                tracing::warn!(
                    store = %st.store,
                    plugin = %st.plugin,
                    companion = %comp.id,
                    "failed to sync companion backup_data policy to daemon.json: {e}"
                );
            }
        }
    }

    async fn probe_companions(
        &self,
        targets: Vec<CompanionProbeTarget>,
        timeout: Duration,
        record_health: bool,
        log_context: &str,
    ) -> HashMap<String, u32> {
        let mut ready_pids = HashMap::new();
        if targets.is_empty() {
            return ready_pids;
        }
        let results = futures::future::join_all(targets.into_iter().map(|t| async {
            let this = self.clone();
            let rid = t.runner_id.clone();
            let started = Instant::now();
            let res = self
                .0
                .runner
                .wait_ready_pid_with(
                    &t.runner_id,
                    move || {
                        this.get_companion_endpoint(&rid)
                            .map(|ep| ep.readiness_probe())
                    },
                    timeout,
                )
                .await;
            (t, started.elapsed(), res)
        }))
        .await;
        for (t, elapsed, res) in results {
            match res {
                Ok(pid) => {
                    if record_health {
                        companion::record_health_seconds(&t.plugin, &t.companion, elapsed);
                    }
                    ready_pids.insert(t.runner_id, pid);
                }
                Err(why) => {
                    let tail = run::log_tail_role(&t.dir, Role::Companion, 5);
                    let detail = if tail.is_empty() {
                        why
                    } else {
                        format!("{why}\n{tail}")
                    };
                    tracing::warn!(
                        store = %t.store,
                        plugin = %t.plugin,
                        companion = %t.companion,
                        scope = companion::scope_code(t.scope),
                        "{log_context}: {detail}"
                    );
                }
            }
        }
        ready_pids
    }

    /// Brings the processes in line with the instances and companion daemons on disk:
    /// 1. Under `change` lock, cleans up all disconnected/orphan instances FIRST (so a hung
    ///    companion can never delay disconnect cleanup), stops unneeded shared daemons, and
    ///    non-blockingly ensures configured companions are spawned.
    /// 2. OUTSIDE `change` lock, probes companions concurrently with a short bounded budget
    ///    ([`RECONCILE_COMPANION_PROBE_TIMEOUT`]) without starving owner mutations (`PUT /companion`,
    ///    `uninstall`, `rollback`, `connect`) or recording steady-state startup latency metrics.
    /// 3. Under `change` lock, re-verifies each live companion PID and starts/refreshes dependent
    ///    plugin instances (restarting any running plugin whose HTTP companion crash-restarted
    ///    onto a new ephemeral port).
    pub async fn reconcile(&self, modules: &Modules) {
        // Phase 1: disconnect/orphan cleanup first + stop unneeded shared daemons + non-blocking
        // spawn of configured companions.
        let probe_targets: Vec<CompanionProbeTarget> = {
            let _g = self.0.change.lock().await;
            let mut active_instances = Vec::new();
            for i in self.instances() {
                let gone = match &i.connection {
                    Some(c) => match connection_exists(modules, c) {
                        Ok(exists) => !exists,
                        Err(e) => {
                            tracing::warn!(instance = %i.id, "plugin connection not looked up: {e}");
                            false
                        }
                    },
                    None => now().saturating_sub(i.created) > ORPHAN_AFTER_MS,
                };
                if gone {
                    let reason = if i.connection.is_some() {
                        audit::StopReason::Disconnected
                    } else {
                        audit::StopReason::Orphan
                    };
                    let inst_comp = self.companion_state(&self.instance_companion_dir(&i.id));
                    if self.drop_instance(&i.id).await.is_err() {
                        // Preserve `instance.json` and retry Vault destruction on the next reconcile.
                        continue;
                    }
                    tracing::info!(instance = %i.id, plugin = %i.plugin, "plugin instance removed");
                    if let Some(comp) = inst_comp {
                        companion::record_lifecycle_metric(
                            &i.plugin,
                            &comp.companion,
                            "stop",
                            "ok",
                        );
                        self.audit(
                            &i.ws,
                            audit::HUB_ACTOR,
                            audit::PluginAuditEvent::CompanionStop(audit::CompanionStopDetail {
                                plugin: i.plugin.clone(),
                                store: i.store.clone(),
                                companion: comp.companion,
                                scope: companion::scope_code(comp.scope).to_owned(),
                                reason,
                            }),
                        )
                        .await;
                    }
                    self.audit(
                        &i.ws,
                        audit::HUB_ACTOR,
                        audit::PluginAuditEvent::InstanceStop(audit::InstanceStopDetail {
                            plugin: i.plugin.clone(),
                            store: i.store.clone(),
                            instance: i.id.clone(),
                            connection: i.connection.clone(),
                            reason,
                        }),
                    )
                    .await;
                    if !self
                        .instances()
                        .iter()
                        .any(|other| other.plugin == i.plugin)
                        && self
                            .shared_companion_state(&i.store, &i.plugin)
                            .is_none_or(|c| c.secret_item.is_none())
                    {
                        crate::metrics::remove_plugin(&i.plugin);
                    }
                } else if i.connection.is_some() {
                    self.record_instance_secret(&i);
                    active_instances.push(i);
                }
            }

            let mut targets = Vec::new();
            for mut st in self.shared_daemons() {
                if st.secret_item.is_none() {
                    self.0.runner.stop(&st.id).await;
                    continue;
                }
                if let Some(done) = self.installed(&st.store, &st.plugin)
                    && done
                        .current
                        .version
                        .unsupported(&done.current.plugin.kind, self.hub_version())
                        .is_none()
                    && let Some(comp) = done.current.version.companion
                    && comp.scope == CompanionScope::Shared
                {
                    let ddir = self.daemon_dir(&st.store, &st.plugin);
                    self.sync_companion_backup_policy("daemons", &ddir, &mut st, &comp);
                    let spec = self.companion_spec(&st, ddir.clone(), &comp, None, None);
                    self.0.runner.ensure(spec);
                    targets.push(CompanionProbeTarget {
                        runner_id: st.id,
                        store: st.store,
                        plugin: st.plugin,
                        companion: comp.id,
                        scope: CompanionScope::Shared,
                        dir: ddir,
                    });
                } else {
                    self.0.runner.stop(&st.id).await;
                }
            }

            for i in &active_instances {
                if let Some(done) = self.installed(&i.store, &i.plugin)
                    && done
                        .current
                        .version
                        .unsupported(&done.current.plugin.kind, self.hub_version())
                        .is_none()
                    && let Some(comp) = done.current.version.companion
                    && comp.scope == CompanionScope::PerInstance
                {
                    let cdir = self.instance_companion_dir(&i.id);
                    let Some(mut cst) = self
                        .companion_state(&cdir)
                        .filter(|s| s.secret_item.is_some())
                    else {
                        tracing::warn!(
                            instance = %i.id,
                            plugin = %i.plugin,
                            "per-instance companion state missing; skipping plugin start"
                        );
                        continue;
                    };
                    self.sync_companion_backup_policy("instances", &cdir, &mut cst, &comp);
                    let spec = self.companion_spec(&cst, cdir.clone(), &comp, None, None);
                    self.0.runner.ensure(spec);
                    targets.push(CompanionProbeTarget {
                        runner_id: cst.id,
                        store: i.store.clone(),
                        plugin: i.plugin.clone(),
                        companion: comp.id,
                        scope: CompanionScope::PerInstance,
                        dir: cdir,
                    });
                }
            }
            targets
        };

        // Phase 2: probe companion readiness OUTSIDE `self.0.change` lock so a hung companion can
        // never starve owner lifecycle actions or block other plugins.
        let ready_pids = self
            .probe_companions(
                probe_targets,
                RECONCILE_COMPANION_PROBE_TIMEOUT,
                false,
                "companion not ready during reconcile; deferring dependent instances",
            )
            .await;

        // Phase 3: re-acquire `change` lock, verify each active instance & its companion PID still
        // match, start missing plugins, and restart any running plugin whose HTTP companion
        // crash-restarted onto a fresh ephemeral port.
        let _g = self.0.change.lock().await;
        for i in self.instances() {
            if i.connection.is_none() {
                continue;
            }
            self.record_instance_secret(&i);
            let Some(done) = self.installed(&i.store, &i.plugin) else {
                tracing::debug!(
                    instance = %i.id,
                    store = %i.store,
                    plugin = %i.plugin,
                    "skipping plugin instance start until package is installed or restored"
                );
                continue;
            };
            if let Some(reason) = done
                .current
                .version
                .unsupported(&done.current.plugin.kind, self.hub_version())
            {
                tracing::warn!(
                    instance = %i.id,
                    store = %i.store,
                    plugin = %i.plugin,
                    version = %done.current.version.version,
                    reason = ?reason,
                    "skipping plugin instance during reconcile: installed version protocol is unsupported"
                );
                continue;
            }
            if let Some(comp) = done.current.version.companion {
                let Some(cstate) = self
                    .companion_state_for_scope(&i, comp.scope)
                    .filter(|s| s.secret_item.is_some())
                else {
                    continue;
                };
                let Some(&probed_pid) = ready_pids.get(&cstate.id) else {
                    tracing::debug!(
                        instance = %i.id,
                        plugin = %i.plugin,
                        "skipping plugin start until companion is ready"
                    );
                    continue;
                };
                if !matches!(self.status(&cstate.id), Status::Running { pid } if pid == probed_pid)
                {
                    continue;
                }
                let Some(live_endpoint) = self.companion_endpoint_url_for(&cstate) else {
                    continue;
                };
                let inst_running = matches!(self.status(&i.id), Status::Running { .. });
                let endpoint_changed = inst_running
                    && self
                        .get_instance_companion_endpoint(&i.id)
                        .as_deref()
                        .is_some_and(|prev_ep| prev_ep != live_endpoint);
                if endpoint_changed {
                    tracing::info!(
                        instance = %i.id,
                        plugin = %i.plugin,
                        companion = %comp.id,
                        "companion endpoint changed after restart; refreshing dependent plugin"
                    );
                    self.0.runner.restart(self.spec(&i)).await;
                } else {
                    self.0.runner.ensure(self.spec(&i));
                }
            } else {
                self.0.runner.ensure(self.spec(&i));
            }
        }
    }

    /// Background library ETag sync task (independent of `reconcile` so slow/failing remote
    /// libraries can never delay disconnect cleanup or process supervision).
    async fn run_store_sync_loop(self, cancel: CancellationToken) {
        let mut did_startup_sync = false;
        let mut next_sync = tokio::time::Instant::now() + STORE_SYNC_STARTUP_DELAY;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep_until(next_sync) => {}
            }
            if !self.0.auto_sync.load(Ordering::Relaxed) {
                next_sync = tokio::time::Instant::now() + STORE_SYNC_INTERVAL;
                continue;
            }
            let only_unread = !did_startup_sync;
            did_startup_sync = true;
            next_sync = tokio::time::Instant::now() + STORE_SYNC_INTERVAL;
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = steve_runtime::round("plugins.store_sync", self.sync_stores(only_unread)) => {}
            }
        }
    }

    /// Rehydrates plugin binaries listed in `installed.lock.json` that are absent under
    /// `plugins/installed/` (e.g. after restoring a backup that intentionally excludes binaries),
    /// verifying each archive against the locked `current_sha256`, preserving restored instance
    /// (and opted-in companion) `data/` directories, and restarting restored companions and
    /// active instances.
    pub async fn restore_from_lockfile(&self) -> LockRestoreReport {
        self.restore_from_lockfile_excluding(&BTreeSet::new())
            .await
            .0
    }

    async fn restore_from_lockfile_excluding(
        &self,
        skip_permanent: &BTreeSet<(String, String, String, String)>,
    ) -> (LockRestoreReport, Vec<(String, String, String, String)>) {
        let mut report = LockRestoreReport::default();
        let mut new_permanent = Vec::new();
        for lp in self.missing_locked_plugins() {
            let key = (
                lp.store.clone(),
                lp.id.clone(),
                lp.current_version.clone(),
                lp.current_sha256.clone(),
            );
            if skip_permanent.contains(&key) {
                continue;
            }
            match self.restore_locked_entry(&lp).await {
                Ok(true) => {
                    record_lifecycle_metric(&lp.id, "restore", "ok");
                    tracing::info!(
                        store = %lp.store,
                        plugin = %lp.id,
                        version = %lp.current_version,
                        "plugin rehydrated from installed.lock.json"
                    );
                    report.restored.push((lp.store, lp.id, lp.current_version));
                }
                Ok(false) => {}
                Err(failure) => {
                    let err_msg = format!("{:#}", failure.error());
                    record_lifecycle_metric(&lp.id, "restore", "error");
                    tracing::warn!(
                        store = %lp.store,
                        plugin = %lp.id,
                        version = %lp.current_version,
                        transient = failure.is_transient(),
                        "plugin restore from installed.lock.json failed: {err_msg}"
                    );
                    if failure.is_transient() {
                        report.retryable.push((lp.store.clone(), lp.id.clone()));
                    } else {
                        new_permanent.push(key);
                    }
                    report.failed.push((lp.store, lp.id, err_msg));
                }
            }
        }
        (report, new_permanent)
    }

    async fn prepare_restored_companion(
        &self,
        root_subdir: &str,
        dir: PathBuf,
        lp: &LockedPlugin,
        comp: &CompanionSpec,
        instance_id: Option<&str>,
        probe_targets: &mut Vec<CompanionProbeTarget>,
    ) {
        let st = match self.build_realigned_companion_state(&dir, comp) {
            Ok(Some(st)) => st,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(
                    store = %lp.store,
                    plugin = %lp.id,
                    companion = %comp.id,
                    instance = instance_id.unwrap_or(""),
                    "failed to realign restored companion state: {e:?}"
                );
                return;
            }
        };
        if let Err(e) =
            self.write_private_in_tree(root_subdir, &dir.join(companion::COMPANION_STATE_FILE), &st)
        {
            tracing::warn!(
                store = %lp.store,
                plugin = %lp.id,
                companion = %comp.id,
                instance = instance_id.unwrap_or(""),
                "failed to persist realigned companion state: {e}"
            );
            return;
        }
        let spec = self.companion_spec(&st, dir.clone(), comp, None, None);
        self.0.runner.restart(spec).await;
        probe_targets.push(CompanionProbeTarget {
            runner_id: st.id,
            store: lp.store.clone(),
            plugin: lp.id.clone(),
            companion: comp.id.clone(),
            scope: comp.scope,
            dir,
        });
    }

    async fn restore_locked_entry(
        &self,
        lp: &LockedPlugin,
    ) -> std::result::Result<bool, RestoreFailure> {
        if !index::id_ok(&lp.store) || !index::id_ok(&lp.id) {
            return Err(RestoreFailure::Permanent(anyhow!(
                "invalid locked plugin identifier {}/{}",
                lp.store,
                lp.id
            )));
        }
        if self.installed(&lp.store, &lp.id).is_some() {
            return Ok(false);
        }

        // Phase 1 (outside `self.0.change` lock): sync store index if needed, verify metadata/sha256,
        // fetch bearer, and stage/unpack the verified archive under `&self.0.dir` (same filesystem
        // as `plugins/installed/`, excluded by backup allowlist).
        let needs_sync = match self.store(&lp.store) {
            Ok(rec) => rec
                .index
                .as_ref()
                .and_then(|idx| idx.plugins.iter().find(|p| p.id == lp.id))
                .and_then(|p| p.version(&lp.current_version))
                .is_none(),
            Err(Refused::NotFound(m)) => {
                return Err(RestoreFailure::Permanent(anyhow!(
                    "store {} unavailable: {m}",
                    lp.store
                )));
            }
            Err(e) => {
                return Err(RestoreFailure::Transient(
                    e.into_anyhow()
                        .context(format!("store {} unavailable", lp.store)),
                ));
            }
        };
        let sync_err = if needs_sync {
            match self.sync_one(&lp.store, true).await {
                Ok(_) => None,
                Err(e) => Some(e.into_anyhow()),
            }
        } else {
            None
        };
        if let Some(other_store) = self.find_plugin_in_other_store(&lp.store, &lp.id) {
            return Err(RestoreFailure::Permanent(anyhow!(
                "plugin {} is already installed from store {}",
                lp.id,
                other_store
            )));
        }

        let rec = match self.store(&lp.store) {
            Ok(rec) => rec,
            Err(Refused::NotFound(m)) => {
                return Err(RestoreFailure::Permanent(anyhow!(
                    "store {} unavailable: {m}",
                    lp.store
                )));
            }
            Err(e) => {
                return Err(RestoreFailure::Transient(
                    e.into_anyhow()
                        .context(format!("store {} unavailable", lp.store)),
                ));
            }
        };
        let Some(index) = rec.index.as_ref() else {
            let reason = sync_err
                .map(|e| format!("store {} index unavailable: {e:#}", lp.store))
                .unwrap_or_else(|| format!("store {} index not synced yet", lp.store));
            return Err(RestoreFailure::Transient(anyhow!(reason)));
        };
        let Some(p) = index.plugins.iter().find(|p| p.id == lp.id) else {
            let err = anyhow!("plugin {} not found in store {}", lp.id, lp.store);
            return Err(if sync_err.is_some() {
                RestoreFailure::Transient(err)
            } else {
                RestoreFailure::Permanent(err)
            });
        };
        let Some(target_ver) = p.version(&lp.current_version) else {
            let err = anyhow!(
                "version {} of {}/{} not found in store index",
                lp.current_version,
                lp.store,
                lp.id
            );
            return Err(if sync_err.is_some() {
                RestoreFailure::Transient(err)
            } else {
                RestoreFailure::Permanent(err)
            });
        };
        if let Some(reason) = target_ver.unsupported(&p.kind, self.hub_version()) {
            return Err(RestoreFailure::Permanent(anyhow!(
                "locked {}/{}@{} is unsupported on this Hub ({reason})",
                lp.store,
                lp.id,
                lp.current_version
            )));
        }
        let Some(artifact) = target_ver.artifact(self.target()) else {
            return Err(RestoreFailure::Permanent(anyhow!(
                "no build for {} of {}/{}@{}",
                self.target(),
                lp.store,
                lp.id,
                lp.current_version
            )));
        };
        if !artifact.sha256.eq_ignore_ascii_case(&lp.current_sha256) {
            return Err(RestoreFailure::Permanent(anyhow!(
                "locked sha256 mismatch for {}/{}@{}: lockfile has {}, store index has {}",
                lp.store,
                lp.id,
                lp.current_version,
                lp.current_sha256,
                artifact.sha256
            )));
        }
        let address =
            Address::parse(&rec.address).map_err(|e| RestoreFailure::Permanent(anyhow!("{e}")))?;
        let at = address
            .artifact_location(&artifact.url)
            .map_err(|e| RestoreFailure::Permanent(anyhow!("{e}")))?;
        let bearer = self
            .store_bearer(&rec)
            .await
            .map_err(|e| RestoreFailure::Transient(e.into_anyhow()))?;
        let dir = self.plugin_dir(&lp.store, &lp.id);
        let extras = target_ver.extra_executables();
        let install_args = InstallArgs {
            address: &address,
            at: &at,
            sha256: &lp.current_sha256,
            expected_size: artifact.size_bytes,
            bearer: bearer.as_deref().map(String::as_str),
            plugin_dir: &dir,
            version: &target_ver.version,
            entry: &target_ver.entry,
            extra_executables: &extras,
            executable: p.is_executable(),
            check: if p.is_executable() {
                no_check
            } else {
                check_theme
            },
        };
        let staged = install::stage_archive(&self.0.http, &install_args, &self.0.dir)
            .await
            .map_err(RestoreFailure::Transient)?;

        // Phase 2 (under `self.0.change` lock): strict TOCTOU identity re-verification, atomic
        // package commit, `installed.json` + lockfile persistence, and non-blocking companion
        // realignment/restart. Once committed, errors only warn and never revert `Ok(true)`.
        let (done, probe_targets) = {
            let _g = self.0.change.lock().await;
            if self.installed(&lp.store, &lp.id).is_some() {
                return Ok(false);
            }
            let still_locked = self.lockfile().ok().flatten().is_some_and(|lock| {
                lock.plugins.iter().any(|cur| {
                    cur.store == lp.store
                        && cur.id == lp.id
                        && cur.current_version == lp.current_version
                        && cur.current_sha256.eq_ignore_ascii_case(&lp.current_sha256)
                })
            });
            if !still_locked {
                return Ok(false);
            }
            if let Err(Refused::NotFound(m)) = self.store(&lp.store) {
                return Err(RestoreFailure::Permanent(anyhow!(
                    "store {} unavailable: {m}",
                    lp.store
                )));
            }
            if let Some(other_store) = self.find_plugin_in_other_store(&lp.store, &lp.id) {
                return Err(RestoreFailure::Permanent(anyhow!(
                    "plugin {} is already installed from store {}",
                    lp.id,
                    other_store
                )));
            }

            install::commit_staged(staged, &dir, &target_ver.version)
                .map_err(RestoreFailure::Transient)?;
            let done = Installed {
                store: lp.store.clone(),
                current: InstalledVersion {
                    plugin: p.meta(),
                    version: target_ver.clone(),
                    sha256: lp.current_sha256.to_ascii_lowercase(),
                    installed: lp.installed,
                },
                previous: None,
            };
            write_json(&dir.join("installed.json"), &done)
                .map_err(|e| RestoreFailure::Transient(e.into()))?;
            self.write_lockfile_without(None)
                .map_err(|e| RestoreFailure::Transient(e.into()))?;

            let active: Vec<Instance> = self
                .instances()
                .into_iter()
                .filter(|i| i.store == lp.store && i.plugin == lp.id && i.connection.is_some())
                .collect();
            let Some(comp) = &done.current.version.companion else {
                for i in &active {
                    self.record_instance_secret(i);
                    self.0.runner.restart(self.spec(i)).await;
                }
                return Ok(true);
            };

            let mut probe_targets = Vec::new();
            match comp.scope {
                CompanionScope::Shared => {
                    self.prepare_restored_companion(
                        "daemons",
                        self.daemon_dir(&lp.store, &lp.id),
                        lp,
                        comp,
                        None,
                        &mut probe_targets,
                    )
                    .await;
                }
                CompanionScope::PerInstance => {
                    for i in &active {
                        self.prepare_restored_companion(
                            "instances",
                            self.instance_companion_dir(&i.id),
                            lp,
                            comp,
                            Some(&i.id),
                            &mut probe_targets,
                        )
                        .await;
                    }
                }
            }
            (done, probe_targets)
        };

        // Phase 3 (outside `self.0.change` lock): probe restored companion readiness concurrently.
        let ready_pids = self
            .probe_companions(
                probe_targets,
                self.0.upgrade_ready_within,
                true,
                "restored companion failed readiness; deferring dependent instances",
            )
            .await;

        // Phase 4 (under `self.0.change` lock): re-verify installed identity and start only
        // dependent instances whose companion proved ready and matches the probed PID.
        if !ready_pids.is_empty() {
            let _g = self.0.change.lock().await;
            if let Some(current) = self.installed(&lp.store, &lp.id)
                && current.current.version.version == done.current.version.version
                && let Some(comp) = current.current.version.companion
            {
                for i in self.instances() {
                    if i.store != lp.store || i.plugin != lp.id || i.connection.is_none() {
                        continue;
                    }
                    let Some(cstate) = self
                        .companion_state_for_scope(&i, comp.scope)
                        .filter(|s| s.secret_item.is_some())
                    else {
                        continue;
                    };
                    let Some(&probed_pid) = ready_pids.get(&cstate.id) else {
                        continue;
                    };
                    if !matches!(self.status(&cstate.id), Status::Running { pid } if pid == probed_pid)
                    {
                        continue;
                    }
                    if self.companion_endpoint_url_for(&cstate).is_none() {
                        continue;
                    }
                    self.record_instance_secret(&i);
                    self.0.runner.restart(self.spec(&i)).await;
                }
            }
        }
        Ok(true)
    }

    /// Background lockfile rehydration loop with bounded exponential backoff for transient
    /// startup outages (runs outside `reconcile` so network retries never delay supervision).
    async fn run_lock_restore_loop(self, cancel: CancellationToken) {
        self.run_lock_restore_loop_with(
            cancel,
            LOCK_RESTORE_INITIAL_BACKOFF,
            LOCK_RESTORE_MAX_BACKOFF,
        )
        .await;
    }

    async fn run_lock_restore_loop_with(
        self,
        cancel: CancellationToken,
        initial_backoff: Duration,
        max_backoff: Duration,
    ) {
        let mut backoff = initial_backoff;
        let mut permanent_failed: BTreeSet<(String, String, String, String)> = BTreeSet::new();
        loop {
            if cancel.is_cancelled() || self.missing_locked_plugins().is_empty() {
                break;
            }
            let (report, new_permanent) = tokio::select! {
                _ = cancel.cancelled() => break,
                res = steve_runtime::round(
                    "plugins.restore_lock",
                    self.restore_from_lockfile_excluding(&permanent_failed),
                ) => res,
            };
            permanent_failed.extend(new_permanent);
            if report.retryable.is_empty() {
                break;
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = backoff.saturating_mul(2).min(max_backoff);
        }
    }

    /// The job the Hub runs: reconciles now, whenever a connection changes (`events`, the bus's
    /// `connection` events), and every 20 seconds. Library ETag auto-sync runs in an independent
    /// cancellable background task so slow or unresponsive registries never block disconnect
    /// cleanup or companion supervision.
    pub async fn supervise(
        self,
        modules: Modules,
        mut events: tokio::sync::mpsc::Receiver<steve_types::Notification>,
    ) {
        let sync_cancel = CancellationToken::new();
        struct Scope {
            runner: run::Runner,
            sync_cancel: CancellationToken,
        }
        impl Drop for Scope {
            fn drop(&mut self) {
                self.sync_cancel.cancel();
                self.runner.cancel_all();
            }
        }
        let _scope = Scope {
            runner: self.0.runner.clone(),
            sync_cancel: sync_cancel.clone(),
        };
        let sync_plugins = self.clone();
        let sync_token = sync_cancel.clone();
        tokio::spawn(async move {
            sync_plugins.run_store_sync_loop(sync_token).await;
        });
        let restore_plugins = self.clone();
        let restore_token = sync_cancel.clone();
        tokio::spawn(async move {
            restore_plugins.run_lock_restore_loop(restore_token).await;
        });
        let mut open = true;
        loop {
            steve_runtime::round("plugins.supervise", self.reconcile(&modules)).await;
            let wait = Duration::from_secs(20);
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                ev = events.recv(), if open => open = ev.is_some(),
            }
            // one pass answers every change that is already waiting
            while events.try_recv().is_ok() {}
        }
    }

    /// `GET /plugins/themes`: the manifest of every installed theme plugin, as its archive carries
    /// it. The web client checks and registers each one; the Hub only knows it is a JSON object.
    pub fn themes(&self) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        for s in subdirs(&self.0.dir.join("installed")) {
            for d in self.installed_in(&s) {
                if d.current.plugin.kind != index::KIND_THEME {
                    continue;
                }
                let file = self
                    .plugin_dir(&s, &d.current.plugin.id)
                    .join(&d.current.version.version)
                    .join(&d.current.version.entry);
                let manifest = read_theme(&file).unwrap_or_else(|e| {
                    tracing::warn!(store = %s, plugin = %d.current.plugin.id, "theme not read: {e:#}");
                    Value::Null
                });
                out.push(json!({
                    "store": s,
                    "plugin": d.current.plugin.id,
                    "name": d.current.plugin.name,
                    "version": d.current.version.version,
                    "manifest": manifest,
                }));
            }
        }
        Ok(out)
    }

    pub fn status(&self, instance: &str) -> Status {
        self.0.runner.status(instance)
    }

    /// Stops every plugin process (tests, and a Hub that is shutting down in order).
    pub async fn stop_all(&self) {
        self.0.runner.stop_all().await;
    }

    /// `GET /plugins`: the libraries with their plugins, what is installed (including rollback
    /// cache info) and the caller's own instances. Addresses, read errors, and shared companion
    /// internal diagnostics/endpoints are the owner's to see.
    pub fn list(&self, who: &Caller, owner: bool) -> std::result::Result<Value, Refused> {
        let instances = self.instances();
        let leftovers = self.refresh_leftovers(false);
        let hub_ver = self.hub_version();
        let store_recs = match self.load_stores() {
            Ok(recs) => recs,
            Err(StoresFileError::InvalidList { detail }) => {
                let mut stores_error = json!({ "code": STORE_LIST_INVALID_CODE });
                if owner {
                    stores_error["detail"] = json!(detail);
                }
                return Ok(json!({
                    "target": self.target(),
                    "owner": owner,
                    "stores": [],
                    "leftovers": leftovers,
                    "stores_error": stores_error,
                }));
            }
            Err(e @ StoresFileError::Io(_)) => return Err(e.into()),
        };
        let mut stores = Vec::new();
        for s in store_recs {
            let mut plugins: Vec<Value> = Vec::new();
            let listed: Vec<&Plugin> = s.index.iter().flat_map(|i| &i.plugins).collect();
            let installed = self.installed_in(&s.id);
            let entry = |p: &Plugin, listed: bool| -> Option<Value> {
                let done = installed.iter().find(|d| d.current.plugin.id == p.id);
                let compat = p.compatible_version(hub_ver);
                let shown = compat.or_else(|| p.latest_version())?;
                let mine: Vec<Value> = instances
                    .iter()
                    .filter(|i| {
                        i.store == s.id && i.plugin == p.id && i.ws == who.ws && i.me == who.me
                    })
                    .map(|i| {
                        let mut item = json!({
                            "instance": i.id,
                            "connection": i.connection,
                            "status": self.status(&i.id),
                        });
                        let has_per_instance_comp = done.is_some_and(|d| {
                            d.current
                                .version
                                .companion
                                .as_ref()
                                .is_some_and(|c| c.scope == CompanionScope::PerInstance)
                        });
                        if has_per_instance_comp
                            && self
                                .companion_state(&self.instance_companion_dir(&i.id))
                                .is_some()
                        {
                            item["companion_status"] =
                                json!(self.status(&companion::instance_runner_id(&i.id)));
                        }
                        item
                    })
                    .collect();
                let versions: Vec<Value> = p
                    .versions
                    .iter()
                    .map(|v| {
                        let unsupported = v.unsupported(&p.kind, hub_ver);
                        json!({
                            "version": v.version,
                            "released_at": v.released_at,
                            "protocol": v.protocol,
                            "min_hub": v.min_hub,
                            "changelog": v.changelog,
                            "compatible": unsupported.is_none(),
                            "unsupported": unsupported,
                            "available": v.artifact(self.target()).is_some(),
                            "has_companion": v.companion.is_some(),
                        })
                    })
                    .collect();
                let update = done.is_some_and(|d| {
                    listed && compat.is_some_and(|cv| cv.semver() > d.current.version.semver())
                });
                let installed_view = done.map(|d| {
                    let companion_view =
                        d.current
                            .version
                            .companion
                            .as_ref()
                            .map(|comp| match comp.scope {
                                CompanionScope::Shared => {
                                    let st = self
                                        .shared_companion_state(&s.id, &p.id)
                                        .filter(|c| c.secret_item.is_some());
                                    let raw_status =
                                        self.status(&companion::shared_runner_id(&s.id, &p.id));
                                    let mut obj = json!({
                                        "id": comp.id,
                                        "scope": companion::scope_code(comp.scope),
                                        "configured": st.is_some(),
                                        "config": comp.config,
                                        "status": companion::status_json(&raw_status, owner),
                                    });
                                    if owner
                                        && let Some(c) = st.as_ref()
                                        && let Some(ep) = self.companion_endpoint_url_for(c)
                                    {
                                        obj["endpoint"] = json!(ep);
                                    }
                                    obj
                                }
                                CompanionScope::PerInstance => json!({
                                    "id": comp.id,
                                    "scope": companion::scope_code(comp.scope),
                                    "configured": false,
                                    "config": comp.config,
                                }),
                            });
                    json!({
                        "version": d.current.version.version,
                        "previous_version": d.previous.as_ref().map(|pv| &pv.version.version),
                        "installed": d.current.installed,
                        "config": d.current.version.config,
                        "has_companion": d.current.version.companion.is_some(),
                        "companion": companion_view,
                    })
                });
                Some(json!({
                    "id": p.id,
                    "name": p.name,
                    "summary": p.summary,
                    "kind": p.kind,
                    "platform": p.platform,
                    "platform_name": p.platform_name,
                    "identities": p.identities,
                    "capabilities": p.capabilities,
                    "version": shown.version,
                    "latest": p.latest,
                    "homepage": p.homepage,
                    "config": shown.config,
                    "has_companion": shown.companion.is_some(),
                    "versions": versions,
                    "listed": listed,
                    "unsupported": p.unsupported(hub_ver),
                    "available": shown.artifact(self.target()).is_some(),
                    "installed": installed_view,
                    "update": update,
                    "connections": mine,
                }))
            };
            for p in &listed {
                if let Some(item) = entry(p, true) {
                    plugins.push(item);
                }
            }
            // installed from an index that no longer lists it: still there, still running
            for d in &installed {
                if !listed.iter().any(|p| p.id == d.current.plugin.id) {
                    let synthetic = Plugin {
                        id: d.current.plugin.id.clone(),
                        kind: d.current.plugin.kind.clone(),
                        name: d.current.plugin.name.clone(),
                        summary: d.current.plugin.summary.clone(),
                        platform: d.current.plugin.platform.clone(),
                        platform_name: d.current.plugin.platform_name.clone(),
                        identities: d.current.plugin.identities.clone(),
                        capabilities: d.current.plugin.capabilities.clone(),
                        homepage: d.current.plugin.homepage.clone(),
                        revoke_hint: d.current.plugin.revoke_hint.clone(),
                        latest: d.current.version.version.clone(),
                        versions: vec![d.current.version.clone()],
                    };
                    if let Some(item) = entry(&synthetic, false) {
                        plugins.push(item);
                    }
                }
            }
            let mut v = json!({
                "id": s.id,
                "name": s.index.as_ref().map(|i| &i.name),
                "updated_at": s.index.as_ref().and_then(|i| i.updated_at),
                "checked": s.checked,
                "needs_refresh": s.needs_refresh,
                "error_code": s.error_code,
                "official": s.address == OFFICIAL_LIBRARY,
                "private": s.private,
                "plugins": plugins,
            });
            if owner {
                v["address"] = json!(s.address);
                v["error"] = json!(s.error);
            } else {
                v["failed"] = json!(s.error.is_some() || s.error_code.is_some());
            }
            stores.push(v);
        }
        Ok(json!({
            "target": self.target(),
            "owner": owner,
            "stores": stores,
            "leftovers": leftovers,
        }))
    }
}

/// The largest theme manifest a theme plugin carries.
const MAX_THEME_BYTES: u64 = 64 * 1024;

/// A theme manifest as the Hub reads it: a JSON object of at most 64 KiB with a string `id`. What
/// it may set is the web client's to check (`web/src/themes/manifest.ts`).
fn read_theme(file: &Path) -> Result<Value> {
    let size = std::fs::metadata(file)
        .with_context(|| file.display().to_string())?
        .len();
    if size > MAX_THEME_BYTES {
        anyhow::bail!("the theme manifest is larger than 64 KiB")
    }
    let v: Value =
        serde_json::from_slice(&read_bytes(file)?).context("the theme manifest is not JSON")?;
    if !v.get("id").is_some_and(Value::is_string) {
        anyhow::bail!("the theme manifest is not an object with an id")
    }
    Ok(v)
}

fn no_check(_: &Path) -> Result<()> {
    Ok(())
}

fn check_theme(file: &Path) -> Result<()> {
    read_theme(file).map(|_| ())
}

#[cfg(all(test, unix))]
mod socket_fallback_tests {
    use super::*;
    use steve_modules::vault::keystore::FileKeyStore;

    #[test]
    fn persist_fallback_socket_updates_instance_json_and_vault_credential() {
        let home = tempfile::tempdir().unwrap();
        let store =
            steve_store::Store::open(home.path().join("steve.sqlite3"), steve_store::NoPublisher)
                .unwrap();
        store.ensure_workspace().unwrap();
        steve_store::testkit::hub::seed_workspace_user(
            &store,
            "default",
            "u1",
            "u1",
            "Owner",
            "u1@example.test",
            "owner",
        )
        .unwrap();
        let vault = steve_modules::vault::Vault::new(
            store.clone(),
            Arc::new(FileKeyStore::open(home.path().join("vault-keys")).unwrap()),
        );
        vault.init("default", "u1").unwrap();
        let cred_item = vault
            .create_credential(
                "default",
                "u1",
                "channel:ext_ws",
                None,
                vec![(
                    steve_channels::adapters::ext_ws::SOCK.to_string(),
                    Zeroizing::new("/tmp/old-stale.sock".to_string()),
                )],
            )
            .unwrap();
        let acc_id = store
            .write(|w| -> steve_store::Result<String> {
                steve_modules::accounts::service::ensure_seeds(w, "default").unwrap();
                let me = steve_modules::contacts::service::ensure_base(
                    w,
                    &Caller {
                        ws: "default".into(),
                        me: "u1".into(),
                    },
                )
                .unwrap();
                let a = steve_store::Accounts(w).insert(
                    "default",
                    &steve_store::account_rows::NewAccount {
                        system_id: "ext_ws".into(),
                        family: "ext_ws".into(),
                        party_id: me.id,
                        kind: "personal".into(),
                        handle: "realm:id:u1".into(),
                        handle_display: "realm:id:u1".into(),
                        display_name: "u1".into(),
                        verified: true,
                        confidence: 1.0,
                        source: "connect".into(),
                        source_label: String::new(),
                    },
                )?;
                steve_store::Connections(w).insert(&steve_store::ConnRow {
                    id: "con_fb_1".into(),
                    workspace_id: "default".into(),
                    account_id: a.id.clone(),
                    adapter: steve_channels::adapters::ext_ws::ADAPTER.into(),
                    auth: "credential".into(),
                    granted_scopes: Vec::new(),
                    caps: vec!["msg.receive".into()],
                    disabled_caps: Vec::new(),
                    credential_item: Some(cred_item.clone()),
                    status: "ok".into(),
                    health: steve_store::HealthState::default(),
                    config: json!({}),
                    last_sync: None,
                    created_by: "u1".into(),
                    revision: 1,
                    created: 1,
                    updated: 1,
                })?;
                Ok(a.id)
            })
            .unwrap();
        let _ = acc_id;

        let plugins = Plugins::new(home.path(), None, store.clone(), vault.clone()).unwrap();
        let inst = Instance {
            id: "inst_fb_1".into(),
            store: "s1".into(),
            plugin: "p1".into(),
            ws: "default".into(),
            me: "u1".into(),
            socket: "/tmp/old-stale.sock".into(),
            config: BTreeMap::new(),
            secret_item: cred_item.clone(),
            connection: Some("con_fb_1".into()),
            created: 1,
        };
        let dir = plugins.instance_dir(&inst.id);
        plugins
            .write_private_in_tree("instances", &dir.join("instance.json"), &inst)
            .unwrap();

        let new_sock = "/tmp/steve-fallback-new.sock";
        plugins.persist_fallback_socket(&inst.id, new_sock);
        plugins.set_plugin_socket(&inst.id, PathBuf::from(new_sock));

        assert_eq!(
            plugins.instance(&inst.id).unwrap().socket,
            new_sock,
            "instance.json must record fallback socket path"
        );
        assert_eq!(
            plugins.live_plugin_socket(&inst.id),
            Some(PathBuf::from(new_sock)),
            "live_plugin_socket must reflect fallback path"
        );
        let stored_sock = vault
            .with_credential_unlogged("default", &cred_item, |cred| {
                cred.text(steve_channels::adapters::ext_ws::SOCK)
                    .map(str::to_owned)
            })
            .unwrap();
        assert_eq!(
            stored_sock.as_deref(),
            Some(new_sock),
            "Vault credential socket_path must stay synchronized with fallback path"
        );
    }
}

fn connection_exists(modules: &Modules, id: &str) -> Result<bool, steve_store::StoreError> {
    modules
        .store
        .read(|r| steve_store::connections::exists(r, id))
}

#[cfg(test)]
mod tests;
