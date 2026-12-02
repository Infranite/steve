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
//! # Running a provider plugin (`kind: "provider"`)
//!
//! Connecting a provider plugin makes one *instance*: non-secret settings in `instance.json`,
//! secret settings and loopback bearer token encrypted in the system Vault, one supervised
//! process, and one external connection. The Hub starts `entry` with these variables and nothing
//! else of its own environment:
//!
//! | Variable | Meaning |
//! |---|---|
//! | `STEVE_PLUGIN_LISTEN` | `127.0.0.1:<port>`: where to serve the protocol, `/ws` and `/v1/media/` |
//! | `STEVE_PLUGIN_TOKEN_FILE` | read-only pipe path (`/dev/fd/4` on Unix) delivering the bearer token (never on disk) |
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
pub mod run;
mod summary;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use steve_channels::adapters::ext_ws::wire::Identity;
use steve_modules::accounts::connections::Connections;
use steve_modules::{Caller, Modules};
use zeroize::Zeroizing;

use self::companion::CompanionState;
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
/// Startup delay before auto-syncing unread libraries (within the 60s boot SLA).
const STORE_SYNC_STARTUP_DELAY: Duration = Duration::from_secs(15);
/// Periodic background ETag refresh cadence for registered libraries.
const STORE_SYNC_INTERVAL: Duration = Duration::from_secs(6 * 3600);
/// An instance left without a connection for this long was a connect that never finished.
const ORPHAN_AFTER_MS: u64 = 10 * 60 * 1000;
const MAX_STORES: usize = 20;
const MAX_VALUE_BYTES: usize = 8 * 1024;
const MAX_AUTH_TOKEN_BYTES: usize = 4096;
const LOCKFILE_FORMAT: u32 = 2;

/// Reserved system-vault field label storing the Hub↔plugin loopback bearer token.
/// Starts with `_`, so it cannot collide with any plugin setting key (`index::id_ok`).
pub(crate) const VAULT_HUB_TOKEN_KEY: &str = "__hub_token";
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
    /// Why the last read failed; the index before it stays.
    #[serde(default)]
    pub error: Option<String>,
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
}

/// One connected plugin: whose it is, where it listens, its non-secret settings and the system
/// vault item holding its secrets and loopback bearer token.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Instance {
    pub id: String,
    pub store: String,
    pub plugin: String,
    pub ws: String,
    pub me: String,
    pub port: u16,
    /// Non-secret settings only (`Field.secret == false`). Secret fields never touch disk.
    #[serde(default)]
    pub config: BTreeMap<String, String>,
    /// System vault item id holding `Field.secret == true` settings and the loopback bearer token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_item: Option<String>,
    /// Set once the connection is made.
    #[serde(default)]
    pub connection: Option<String>,
    pub created: u64,
}

/// Validated plugin settings split by sensitivity so secrets never reach disk.
struct CheckedValues {
    plain: BTreeMap<String, String>,
    secrets: BTreeMap<String, Zeroizing<String>>,
}

/// Why a request was refused, as the API answers it.
#[derive(Debug)]
pub enum Refused {
    /// 404: no such library, plugin or version.
    NotFound(String),
    /// A status with a sentence for the person.
    Rule(u16, String),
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
            Refused::NotFound(m) | Refused::Rule(_, m) => anyhow!("{m}"),
            Refused::Connection(e) => anyhow!("{e}"),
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

struct Inner {
    dir: PathBuf,
    client: reqwest::Client,
    target: String,
    hub_version: Option<semver::Version>,
    /// The first library of an installation whose list was never changed.
    first: Option<String>,
    auto_sync: AtomicBool,
    upgrade_ready_within: Duration,
    /// One change to the libraries or to what is installed at a time.
    change: tokio::sync::Mutex<()>,
    runner: Runner,
    store: steve_store::Store,
    vault: steve_modules::vault::Vault,
}

#[derive(Clone)]
pub struct Plugins(Arc<Inner>);

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut f = o.open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

fn write_json<T: Serialize>(path: &Path, v: &T) -> std::io::Result<()> {
    write_private(path, &serde_json::to_vec_pretty(v)?)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(serde_json::from_slice(
        &std::fs::read(path).with_context(|| path.display().to_string())?,
    )?)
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
            let _ = std::fs::remove_dir_all(dir.join(old));
        }
    }
}

/// Removes a directory if present, logging any unexpected error without failing the caller.
fn remove_dir_quiet(path: &Path, label: &str) {
    if let Err(e) = std::fs::remove_dir_all(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(dir = %path.display(), label, "plugin directory not removed: {e}");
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
        let home = crate::config::resolve(home);
        let first = match first.as_deref().map(str::trim) {
            Some("off") | Some("") => None,
            Some(a) => Some(a.to_string()),
            None => Some(OFFICIAL_LIBRARY.to_string()),
        };
        let hub_version =
            option_env!("STEVE_BUILD_VERSION").and_then(|v| semver::Version::parse(v).ok());
        Ok(Plugins(Arc::new(Inner {
            dir: home.join("plugins"),
            client: install::client()?,
            target: env!("STEVE_BUILD_TARGET").to_string(),
            hub_version,
            first,
            auto_sync: AtomicBool::new(true),
            upgrade_ready_within: UPGRADE_READY_WITHIN,
            change: tokio::sync::Mutex::new(()),
            runner,
            store,
            vault,
        })))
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

    /// The libraries: the stored list, or the first library of an installation that never
    /// changed it (not yet read until the startup auto-sync or owner refresh).
    pub fn stores(&self) -> Result<Vec<StoreRec>> {
        let file = self.stores_file();
        if file.exists() {
            return read_json(&file);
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
                etag: None,
                private: false,
                auth_item: None,
                auth_ws: None,
                index: None,
            })
            .into_iter()
            .collect())
    }

    fn store(&self, id: &str) -> Result<StoreRec, Refused> {
        self.stores()?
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
        match install::read_index(&self.0.client, &address.index_location(), bearer, etag).await? {
            FetchedIndex::NotModified => Ok(None),
            FetchedIndex::Body { bytes, etag } => Ok(Some((index::parse(&bytes)?, etag))),
        }
    }

    /// Adds a library: its v2 index is read first, and an address without a readable index is not
    /// added. For private HTTPS/GitHub libraries, `auth_token` is stored encrypted in the system
    /// Vault and never written to `stores.json`.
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
        let _g = self.0.change.lock().await;
        let mut stores = self.stores()?;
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
        let Some((index, etag)) = self
            .fetch_index(&address, auth_token.as_deref().map(String::as_str), None)
            .await?
        else {
            return Err(Refused::rule("unexpected 304 when adding library"));
        };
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
            etag,
            private,
            auth_item: auth_item.clone(),
            auth_ws: auth_ws.clone(),
            index: Some(index),
        };
        stores.push(rec.clone());
        if let Err(e) = write_json(&self.stores_file(), &stores) {
            if let Some(item_id) = auth_item.as_deref() {
                self.destroy_secret_item(&who.ws, &who.me, item_id).await;
            }
            return Err(e.into());
        }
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

    async fn sync_one_locked(
        &self,
        id: &str,
        respect_test_guard: bool,
    ) -> Result<Option<StoreRec>, Refused> {
        let mut stores = self.stores()?;
        let rec = stores
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or_else(|| Refused::NotFound(steve_i18n::t!("hub.plugins.no_library")))?;
        let address = Address::parse(&rec.address)?;
        if respect_test_guard
            && let index::Location::Url(u) = address.index_location()
            && steve_modules::net::check_url(&u).is_err()
        {
            return Ok(None);
        }
        let bearer = self.store_bearer(rec).await?;
        let started = Instant::now();
        let sync_result = match self
            .fetch_index(
                &address,
                bearer.as_deref().map(String::as_str),
                rec.etag.as_deref(),
            )
            .await
        {
            Ok(Some((index, etag))) => {
                rec.index = Some(index);
                rec.etag = etag;
                rec.checked = Some(now());
                rec.error = None;
                "ok"
            }
            Ok(None) => {
                rec.checked = Some(now());
                rec.error = None;
                "not_modified"
            }
            Err(e) => {
                rec.error = Some(format!("{e:#}"));
                "error"
            }
        };
        let elapsed = started.elapsed().as_secs_f64();
        metrics::counter!(
            "steve_plugin_store_sync_total",
            "store" => rec.id.clone(),
            "result" => sync_result
        )
        .increment(1);
        metrics::histogram!(
            "steve_plugin_store_sync_seconds",
            "store" => rec.id.clone()
        )
        .record(elapsed);
        let out = rec.clone();
        write_json(&self.stores_file(), &stores)?;
        Ok(Some(out))
    }

    /// Reads a library's index again (manual owner action; audited). A failed read is recorded on
    /// the library and the index it had stays, so what is installed keeps its description.
    pub async fn refresh(&self, who: &Caller, id: &str) -> Result<StoreRec, Refused> {
        let _g = self.0.change.lock().await;
        let out = self
            .sync_one_locked(id, false)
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
    /// when outbound real-host guard is active, and does not write noisy manual-refresh audit rows.
    pub async fn sync_stores(&self, only_unread: bool) {
        let ids: Vec<(String, bool)> = match self.stores() {
            Ok(list) => list
                .into_iter()
                .map(|s| (s.id, s.checked.is_some()))
                .collect(),
            Err(e) => {
                tracing::warn!("plugin stores not read for auto-sync: {e:#}");
                return;
            }
        };
        for (id, checked) in ids {
            if only_unread && checked {
                continue;
            }
            let _g = self.0.change.lock().await;
            if let Err(e) = self.sync_one_locked(&id, true).await {
                tracing::debug!(store = %id, "plugin store auto-sync skipped/failed: {e:?}");
            }
        }
    }

    /// Removes a library nothing is installed from, destroying any private Vault auth token.
    pub async fn remove_store(&self, who: &Caller, id: &str) -> Result<(), Refused> {
        let _g = self.0.change.lock().await;
        let mut stores = self.stores()?;
        let Some(removed) = stores.iter().find(|s| s.id == id).cloned() else {
            return Err(Refused::NotFound(steve_i18n::t!("hub.plugins.no_library")));
        };
        if !self.installed_in(id).is_empty() {
            return Err(Refused::conflict(steve_i18n::t!(
                "hub.plugins.library_in_use"
            )));
        }
        stores.retain(|s| s.id != id);
        write_json(&self.stores_file(), &stores)?;
        if let (Some(item_id), Some(ws)) =
            (removed.auth_item.as_deref(), removed.auth_ws.as_deref())
        {
            self.destroy_secret_item(ws, &who.me, item_id).await;
        }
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

    fn find_plugin_in_other_store(&self, store: &str, plugin: &str) -> Option<String> {
        for other_store in subdirs(&self.0.dir.join("installed")) {
            if other_store != store && self.installed(&other_store, plugin).is_some() {
                return Some(other_store);
            }
        }
        None
    }

    /// Installs the latest compatible version (or `requested_version` when specified), retaining
    /// the previous version in the rollback cache. When upgrading a plugin with running instances,
    /// verifies restarted instances become ready and automatically rolls back to `previous` on
    /// startup failure.
    pub async fn install(
        &self,
        who: &Caller,
        store: &str,
        plugin: &str,
        requested_version: Option<&str>,
    ) -> Result<Installed, Refused> {
        let _g = self.0.change.lock().await;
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
                if v.unsupported(&p.kind, self.hub_version()).is_some() {
                    return Err(Refused::rule(steve_i18n::t!("hub.plugins.needs_newer")));
                }
                v
            }
            None => p
                .compatible_version(self.hub_version())
                .ok_or_else(|| Refused::rule(steve_i18n::t!("hub.plugins.needs_newer")))?,
        };
        let artifact = target_ver.artifact(self.target()).ok_or_else(|| {
            Refused::rule(steve_i18n::t!(
                "hub.plugins.no_build",
                target = self.target()
            ))
        })?;
        let address = Address::parse(&rec.address)?;
        let at = address.artifact_location(&artifact.url)?;
        let bearer = self.store_bearer(&rec).await?;
        let dir = self.plugin_dir(store, plugin);
        let extras = target_ver.extra_executables();
        if let Err(e) = install::install(
            &self.0.client,
            InstallArgs {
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
            return Err(e.into());
        }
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
        write_json(&dir.join("installed.json"), &done)?;
        self.write_lockfile()?;
        prune_versions(
            &dir,
            &done.current.version.version,
            done.previous.as_ref().map(|v| v.version.version.as_str()),
        );

        // Restart bundled companion daemon(s) FIRST, then active plugin instances, rolling
        // both back atomically if either fails readiness on a version change.
        let active: Vec<Instance> = self
            .instances()
            .into_iter()
            .filter(|i| i.store == store && i.plugin == plugin && i.connection.is_some())
            .collect();
        let is_version_change = previous
            .as_ref()
            .is_some_and(|prev| prev.current.version.version != done.current.version.version);
        let mut companion_restarted: Option<String> = None;
        let mut failure: Option<(String, String)> = None;

        if let Some(new_comp) = &done.current.version.companion {
            match new_comp.scope {
                CompanionScope::Shared => {
                    let ddir = self.daemon_dir(store, plugin);
                    if let Some(st) = self.realign_companion_state(&ddir, new_comp)? {
                        match self
                            .start_and_probe_companion(
                                &st,
                                ddir,
                                new_comp,
                                self.0.upgrade_ready_within,
                                true,
                            )
                            .await
                        {
                            Ok(()) => companion_restarted = Some(new_comp.id.clone()),
                            Err(detail) => failure = Some((st.id, detail)),
                        }
                    }
                }
                CompanionScope::PerInstance => {
                    for i in &active {
                        let ddir = self.instance_companion_dir(&i.id);
                        if let Some(st) = self.realign_companion_state(&ddir, new_comp)? {
                            match self
                                .start_and_probe_companion(
                                    &st,
                                    ddir,
                                    new_comp,
                                    self.0.upgrade_ready_within,
                                    true,
                                )
                                .await
                            {
                                Ok(()) => companion_restarted = Some(new_comp.id.clone()),
                                Err(detail) => {
                                    failure = Some((st.id, detail));
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        } else {
            self.0
                .runner
                .stop(&companion::shared_runner_id(store, plugin))
                .await;
            for i in &active {
                self.0
                    .runner
                    .stop(&companion::instance_runner_id(&i.id))
                    .await;
            }
        }

        if failure.is_none() {
            for i in &active {
                self.0.runner.restart(self.spec(i)).await;
            }
            if is_version_change && !active.is_empty() {
                for i in &active {
                    if let Err(why) = self
                        .0
                        .runner
                        .ready(&i.id, i.port, self.0.upgrade_ready_within)
                        .await
                    {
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
        }

        if let Some((failed_id, detail)) = failure {
            if is_version_change && let Some(prev_ver) = prev_slot.clone() {
                tracing::warn!(
                    store,
                    plugin,
                    process = %failed_id,
                    from = %prev_ver.version.version,
                    to = %done.current.version.version,
                    "plugin upgrade failed readiness; rolling back automatically"
                );
                let restored = Installed {
                    store: store.to_owned(),
                    current: prev_ver.clone(),
                    previous: None,
                };
                write_json(&dir.join("installed.json"), &restored)?;
                self.write_lockfile()?;
                prune_versions(&dir, &prev_ver.version.version, None);
                self.restart_companions_for_version(
                    store,
                    plugin,
                    &prev_ver.version,
                    &active,
                    self.0.upgrade_ready_within,
                )
                .await;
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
                for i in &active {
                    self.0.runner.restart(self.spec(i)).await;
                }
                record_lifecycle_metric(plugin, "upgrade", "auto_rollback");
                self.audit(
                    &who.ws,
                    &who.me,
                    audit::PluginAuditEvent::Upgrade(audit::UpgradeDetail {
                        plugin: plugin.to_owned(),
                        store: store.to_owned(),
                        from: prev_ver.version.version.clone(),
                        to: done.current.version.version.clone(),
                        sha256: done.current.sha256.clone(),
                        auto_rollback: true,
                    }),
                )
                .await;
                return Err(Refused::Rule(
                    502,
                    steve_i18n::t!(
                        "hub.plugins.upgrade_rolled_back",
                        to = done.current.version.version,
                        from = prev_ver.version.version,
                        detail = detail
                    ),
                ));
            }
            if let Some(comp) = &done.current.version.companion {
                companion::record_lifecycle_metric(plugin, &comp.id, "start", "error");
            }
            return Err(Refused::Rule(
                502,
                steve_i18n::t!("hub.plugins.companion_not_started", detail = detail),
            ));
        }
        if let Some(comp_id) = companion_restarted {
            companion::record_lifecycle_metric(
                plugin,
                &comp_id,
                if is_version_change {
                    "upgrade"
                } else {
                    "start"
                },
                "ok",
            );
        }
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
        record_lifecycle_metric(plugin, op, "ok");
        self.audit(&who.ws, &who.me, event).await;
        Ok(done)
    }

    /// Rolls an installed plugin back to its locally cached `previous` version (instant, zero
    /// network download) or to an explicit historical version listed in its store's `versions[]`.
    /// Restarts any bundled companion daemon before restarting dependent plugin instances.
    pub async fn rollback(
        &self,
        who: &Caller,
        store: &str,
        plugin: &str,
        target_version: Option<&str>,
    ) -> Result<Installed, Refused> {
        let _g = self.0.change.lock().await;
        let cur = self
            .installed(store, plugin)
            .ok_or_else(|| Refused::NotFound(steve_i18n::t!("hub.plugins.not_installed")))?;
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
            drop(_g);
            let want = target_version.expect("target_version is Some when use_cached is false");
            return self.install(who, store, plugin, Some(want)).await;
        }
        let Some(prev) = cached_prev.cloned() else {
            return Err(Refused::rule(steve_i18n::t!("hub.plugins.no_previous")));
        };
        let from_ver = cur.current.version.version.clone();
        let done = Installed {
            store: store.to_owned(),
            current: prev,
            previous: Some(cur.current),
        };
        write_json(&dir.join("installed.json"), &done)?;
        self.write_lockfile()?;
        let active: Vec<Instance> = self
            .instances()
            .into_iter()
            .filter(|i| i.store == store && i.plugin == plugin && i.connection.is_some())
            .collect();
        let comp_ok = self
            .restart_companions_for_version(
                store,
                plugin,
                &done.current.version,
                &active,
                self.0.upgrade_ready_within,
            )
            .await;
        if let Some(comp) = &done.current.version.companion {
            companion::record_lifecycle_metric(
                plugin,
                &comp.id,
                "rollback",
                if comp_ok { "ok" } else { "error" },
            );
        }
        for i in &active {
            self.0.runner.restart(self.spec(i)).await;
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
        self.0
            .runner
            .stop(&companion::shared_runner_id(store, plugin))
            .await;
        let ddir = self.daemon_dir(store, plugin);
        let stopped_companion = self.companion_state(&ddir);
        if let Some(mut st) = stopped_companion.clone() {
            if let Some(item_id) = st.secret_item.take() {
                self.destroy_secret_item(&st.ws, &who.me, &item_id).await;
            }
            if purge_data {
                remove_dir_quiet(&ddir, "companion");
            } else {
                st.config.clear();
                let _ = write_json(&ddir.join(companion::COMPANION_STATE_FILE), &st);
            }
        } else if purge_data {
            remove_dir_quiet(&ddir, "companion");
        }
        std::fs::remove_dir_all(self.plugin_dir(store, plugin))?;
        self.write_lockfile_without(Some((store, plugin)))?;
        tracing::info!(store, plugin, purge_data, "plugin uninstalled");
        if let Some(st) = stopped_companion {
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
    ) -> Result<run::PreparedSecrets> {
        let cur = self
            .companion_state(dir)
            .unwrap_or_else(|| fallback.clone());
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
                        Ok(run::PreparedSecrets {
                            config_json: Zeroizing::new(serde_json::to_vec(&merged)?),
                            token: Zeroizing::new(token.as_bytes().to_vec()),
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

    fn companion_spec(&self, state: &CompanionState, dir: PathBuf, args: Vec<String>) -> Spec {
        let this = self.clone();
        let (store, plugin) = (state.store.clone(), state.plugin.clone());
        let secret_plugins = self.clone();
        let secret_dir = dir.clone();
        let secret_state = state.clone();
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
        Spec {
            id: state.id.clone(),
            role: Role::Companion,
            plugin: state.plugin.clone(),
            companion: Some(state.companion.clone()),
            dir,
            listen: state.listen.clone(),
            args,
            extra_env: Vec::new(),
            exe: Box::new(move || {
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
                secret_plugins.prepare_companion_secrets(&secret_dir, &secret_state)
            }),
            on_crash_alert: Some(on_crash_alert),
        }
    }

    fn realign_companion_state(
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
        let (listen, port, socket) = companion::allocate_listen(dir, &comp.health, Some(&st))?;
        st.companion = comp.id.clone();
        st.scope = comp.scope;
        st.listen = listen;
        st.port = port;
        st.socket = socket;
        write_json(&dir.join(companion::COMPANION_STATE_FILE), &st)?;
        Ok(Some(st))
    }

    async fn start_and_probe_companion(
        &self,
        state: &CompanionState,
        dir: PathBuf,
        comp: &CompanionSpec,
        within: Duration,
        restart: bool,
    ) -> Result<(), String> {
        let probe =
            companion::readiness_probe(state, &comp.health).map_err(|e| format!("{e:#}"))?;
        let spec = self.companion_spec(state, dir.clone(), comp.args.clone());
        if restart {
            self.0.runner.restart(spec).await;
        } else {
            self.0.runner.ensure(spec);
        }
        let started = Instant::now();
        let res = self.0.runner.wait_ready(&state.id, &probe, within).await;
        companion::record_health_seconds(&state.plugin, &comp.id, started.elapsed());
        res.map_err(|why| {
            let tail = run::log_tail_role(&dir, Role::Companion, 5);
            if tail.is_empty() {
                why
            } else {
                format!("{why}\n{tail}")
            }
        })
    }

    async fn restart_companions_for_version(
        &self,
        store: &str,
        plugin: &str,
        ver: &PluginVersion,
        active: &[Instance],
        within: Duration,
    ) -> bool {
        let Some(comp) = &ver.companion else {
            self.0
                .runner
                .stop(&companion::shared_runner_id(store, plugin))
                .await;
            for i in active {
                self.0
                    .runner
                    .stop(&companion::instance_runner_id(&i.id))
                    .await;
            }
            return true;
        };
        let mut all_ok = true;
        match comp.scope {
            CompanionScope::Shared => {
                let ddir = self.daemon_dir(store, plugin);
                match self.realign_companion_state(&ddir, comp) {
                    Ok(Some(st)) => {
                        if let Err(detail) = self
                            .start_and_probe_companion(&st, ddir, comp, within, true)
                            .await
                        {
                            tracing::warn!(
                                store,
                                plugin,
                                companion = %comp.id,
                                "companion not ready after version switch: {detail}"
                            );
                            all_ok = false;
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::warn!(store, plugin, "companion state realign failed: {e:?}");
                        all_ok = false;
                    }
                }
            }
            CompanionScope::PerInstance => {
                for i in active {
                    let ddir = self.instance_companion_dir(&i.id);
                    match self.realign_companion_state(&ddir, comp) {
                        Ok(Some(st)) => {
                            if let Err(detail) = self
                                .start_and_probe_companion(&st, ddir, comp, within, true)
                                .await
                            {
                                tracing::warn!(
                                    store,
                                    plugin,
                                    instance = %i.id,
                                    companion = %comp.id,
                                    "per-instance companion not ready after version switch: {detail}"
                                );
                                all_ok = false;
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            tracing::warn!(
                                store,
                                plugin,
                                instance = %i.id,
                                "per-instance companion state realign failed: {e:?}"
                            );
                            all_ok = false;
                        }
                    }
                }
            }
        }
        all_ok
    }

    #[allow(clippy::too_many_arguments)]
    async fn provision_companion_state(
        &self,
        who: &Caller,
        store: &str,
        plugin: &str,
        comp: &CompanionSpec,
        dir: &Path,
        runner_id: String,
        values: BTreeMap<String, String>,
    ) -> Result<(CompanionState, Option<String>), Refused> {
        let checked = Self::check_values(&comp.config, values)?;
        let existing = self.companion_state(dir);
        let (listen, port, socket) =
            companion::allocate_listen(dir, &comp.health, existing.as_ref())?;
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

        let state = CompanionState {
            id: runner_id,
            store: store.to_owned(),
            plugin: plugin.to_owned(),
            companion: comp.id.clone(),
            scope: comp.scope,
            ws: who.ws.clone(),
            me: who.me.clone(),
            listen,
            port,
            socket,
            config: checked.plain,
            secret_item: Some(secret_item.clone()),
            created: existing.as_ref().map_or_else(now, |e| e.created),
        };
        if let Err(e) = write_json(&dir.join(companion::COMPANION_STATE_FILE), &state) {
            self.destroy_secret_item(&who.ws, &who.me, &secret_item)
                .await;
            return Err(e.into());
        }
        let prev_secret = existing.and_then(|e| e.secret_item);
        Ok((state, prev_secret))
    }

    /// Configures (or reconfigures) and starts a plugin's shared bundled companion daemon.
    /// Owner-only: secrets go exclusively to the system Vault; persistent `data/` stays intact.
    pub async fn configure_companion(
        &self,
        who: &Caller,
        store: &str,
        plugin: &str,
        values: BTreeMap<String, String>,
    ) -> Result<Value, Refused> {
        let _g = self.0.change.lock().await;
        let done = self
            .installed(store, plugin)
            .ok_or_else(|| Refused::NotFound(steve_i18n::t!("hub.plugins.not_installed")))?;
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
        let (state, prev_secret) = self
            .provision_companion_state(who, store, plugin, comp, &ddir, runner_id, values)
            .await?;
        if let Some(old_item) = prev_secret.as_deref() {
            self.destroy_secret_item(&who.ws, &who.me, old_item).await;
        }
        if let Err(detail) = self
            .start_and_probe_companion(&state, ddir, comp, companion::COMPANION_READY_WITHIN, true)
            .await
        {
            self.0.runner.stop(&state.id).await;
            companion::record_lifecycle_metric(plugin, &comp.id, "configure", "error");
            return Err(Refused::Rule(
                502,
                steve_i18n::t!("hub.plugins.companion_not_started", detail = detail),
            ));
        }
        for i in self.instances() {
            if i.store == store && i.plugin == plugin && i.connection.is_some() {
                self.0.runner.restart(self.spec(&i)).await;
            }
        }
        companion::record_lifecycle_metric(plugin, &comp.id, "start", "ok");
        self.audit(
            &who.ws,
            &who.me,
            audit::PluginAuditEvent::CompanionStart(audit::CompanionStartDetail {
                plugin: plugin.to_owned(),
                store: store.to_owned(),
                companion: state.companion.clone(),
                scope: companion::scope_code(state.scope).to_owned(),
                version: done.current.version.version,
            }),
        )
        .await;
        Ok(json!({
            "id": state.companion,
            "scope": companion::scope_code(state.scope),
            "configured": true,
            "status": self.status(&state.id),
            "endpoint": companion::endpoint(&state),
        }))
    }

    fn companion_state_for_instance(&self, inst: &Instance) -> Option<CompanionState> {
        let done = self.installed(&inst.store, &inst.plugin)?;
        let comp = done.current.version.companion.as_ref()?;
        match comp.scope {
            CompanionScope::Shared => self.shared_companion_state(&inst.store, &inst.plugin),
            CompanionScope::PerInstance => {
                self.companion_state(&self.instance_companion_dir(&inst.id))
            }
        }
    }

    fn prepare_secrets(&self, fallback: &Instance) -> Result<run::PreparedSecrets> {
        let cur = self
            .instance(&fallback.id)
            .unwrap_or_else(|| fallback.clone());
        let res = (|| -> Result<run::PreparedSecrets> {
            let item_id = cur.secret_item.as_deref().ok_or_else(|| {
                anyhow!(
                    "plugin instance {} has no vault secret item; reconnect it",
                    cur.id
                )
            })?;
            let companion_token = if let Some(done) = self.installed(&cur.store, &cur.plugin)
                && done.current.version.companion.is_some()
            {
                let cstate = self.companion_state_for_instance(&cur).ok_or_else(|| {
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
                    item_id,
                    &cur.id,
                    PLUGIN_START_SECRET_PURPOSE,
                    |cred| -> Result<run::PreparedSecrets> {
                        let token = cred.text(VAULT_HUB_TOKEN_KEY).ok_or_else(|| {
                            anyhow!("plugin secret item is missing {VAULT_HUB_TOKEN_KEY}")
                        })?;
                        let mut merged: BTreeMap<&str, &str> = BTreeMap::new();
                        for (k, v) in &cur.config {
                            merged.insert(k.as_str(), v.as_str());
                        }
                        for label in cred.labels() {
                            if label == VAULT_HUB_TOKEN_KEY {
                                continue;
                            }
                            if let Some(val) = cred.text(label) {
                                merged.insert(label, val);
                            }
                        }
                        let config_json = Zeroizing::new(serde_json::to_vec(&merged)?);
                        let token = Zeroizing::new(token.as_bytes().to_vec());
                        Ok(run::PreparedSecrets {
                            config_json,
                            token,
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
        let this = self.clone();
        let (store, plugin) = (i.store.clone(), i.plugin.clone());
        let secret_plugins = self.clone();
        let secret_inst = i.clone();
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
        let extra_env = self
            .companion_state_for_instance(i)
            .map(|c| {
                vec![(
                    "STEVE_PLUGIN_COMPANION_ENDPOINT".to_string(),
                    companion::endpoint(&c),
                )]
            })
            .unwrap_or_default();
        Spec {
            id: i.id.clone(),
            role: Role::Plugin,
            plugin: i.plugin.clone(),
            companion: None,
            dir: self.instance_dir(&i.id),
            listen: format!("127.0.0.1:{}", i.port),
            args: Vec::new(),
            extra_env,
            exe: Box::new(move || {
                let done = this
                    .installed(&store, &plugin)
                    .ok_or_else(|| anyhow!("{store}/{plugin} is not installed"))?;
                Ok(this
                    .plugin_dir(&store, &plugin)
                    .join(&done.current.version.version)
                    .join(&done.current.version.entry))
            }),
            secrets: Arc::new(move || secret_plugins.prepare_secrets(&secret_inst)),
            on_crash_alert: Some(on_crash_alert),
        }
    }

    async fn destroy_secret_item(&self, ws: &str, actor: &str, item_id: &str) {
        let store = self.0.store.clone();
        let vault = self.0.vault.clone();
        let ws = ws.to_owned();
        let actor = actor.to_owned();
        let item = item_id.to_owned();
        let res = tokio::task::spawn_blocking(move || {
            store.write(|tx| vault.destroy_item(tx, &ws, &actor, &item))
        })
        .await;
        match res {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                tracing::warn!(item = %item_id, "plugin vault secret not destroyed: {e}");
            }
            Err(e) => {
                tracing::warn!(item = %item_id, "plugin vault secret cleanup task failed: {e}");
            }
        }
    }

    async fn drop_instance(&self, id: &str) {
        let inst = self.instance(id);
        let inst_comp = self.companion_state(&self.instance_companion_dir(id));
        self.0.runner.stop(id).await;
        self.0.runner.stop(&companion::instance_runner_id(id)).await;
        if let Some(inst) = inst
            && let Some(item_id) = inst.secret_item.as_deref()
        {
            self.destroy_secret_item(&inst.ws, &inst.me, item_id).await;
        }
        if let Some(comp) = inst_comp
            && let Some(item_id) = comp.secret_item.as_deref()
        {
            self.destroy_secret_item(&comp.ws, &comp.me, item_id).await;
        }
        remove_dir_quiet(&self.instance_dir(id), "instance");
    }

    async fn replace_connection_instances(
        &self,
        who: &Caller,
        keep_instance_id: &str,
        connection_id: &str,
    ) {
        for other in self.instances() {
            if other.id != keep_instance_id && other.connection.as_deref() == Some(connection_id) {
                let inst_comp = self.companion_state(&self.instance_companion_dir(&other.id));
                self.drop_instance(&other.id).await;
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
    /// connection row.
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
                for inst in self.0.instances() {
                    if inst.ws == ws && inst.connection.as_deref() == Some(connection_id) {
                        if let Some(item_id) = inst.secret_item.as_deref() {
                            self.0.0.vault.destroy_item(tx, ws, &inst.me, item_id)?;
                        }
                        if let Some(comp) = self
                            .0
                            .companion_state(&self.0.instance_companion_dir(&inst.id))
                            && let Some(item_id) = comp.secret_item.as_deref()
                        {
                            self.0.0.vault.destroy_item(tx, ws, &comp.me, item_id)?;
                        }
                    }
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
        mut values: BTreeMap<String, String>,
    ) -> Result<CheckedValues, Refused> {
        let mut plain = BTreeMap::new();
        let mut secrets = BTreeMap::new();
        let mut wrong = Vec::new();
        for f in fields {
            let raw = Zeroizing::new(values.remove(&f.key).unwrap_or_default());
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
    /// bundled companion daemon is healthy before starting the plugin instance. Anything that
    /// fails takes the instance (and any per-instance companion) and its Vault secrets with it.
    #[allow(clippy::too_many_arguments)]
    pub async fn connect(
        &self,
        conns: &Connections,
        who: &Caller,
        store: &str,
        plugin: &str,
        identity: Option<Identity>,
        values: BTreeMap<String, String>,
        companion_values: Option<BTreeMap<String, String>>,
    ) -> Result<Value, Refused> {
        let done = self
            .installed(store, plugin)
            .ok_or_else(|| Refused::NotFound(steve_i18n::t!("hub.plugins.not_installed")))?;
        let meta = &done.current.plugin;
        let ver = &done.current.version;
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
        let mut per_instance_companion_values: Option<BTreeMap<String, String>> = None;
        if let Some(comp) = &ver.companion {
            match comp.scope {
                CompanionScope::Shared => {
                    let _g = self.0.change.lock().await;
                    let ddir = self.daemon_dir(store, plugin);
                    let existing = self
                        .companion_state(&ddir)
                        .filter(|s| s.secret_item.is_some());
                    let state = match existing {
                        Some(st) => st,
                        None if comp.config.iter().all(|f| !f.required) => {
                            let (st, _) = self
                                .provision_companion_state(
                                    who,
                                    store,
                                    plugin,
                                    comp,
                                    &ddir,
                                    companion::shared_runner_id(store, plugin),
                                    BTreeMap::new(),
                                )
                                .await?;
                            st
                        }
                        None => {
                            return Err(Refused::rule(steve_i18n::t!(
                                "hub.plugins.companion_not_configured"
                            )));
                        }
                    };
                    if !matches!(self.status(&state.id), Status::Running { .. }) {
                        if let Err(detail) = self
                            .start_and_probe_companion(
                                &state,
                                ddir,
                                comp,
                                companion::COMPANION_READY_WITHIN,
                                false,
                            )
                            .await
                        {
                            companion::record_lifecycle_metric(plugin, &comp.id, "start", "error");
                            return Err(Refused::Rule(
                                502,
                                steve_i18n::t!(
                                    "hub.plugins.companion_not_started",
                                    detail = detail
                                ),
                            ));
                        }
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
                    let _ = Self::check_values(&comp.config, raw.clone())?;
                    per_instance_companion_values = Some(raw);
                }
            }
        }

        let token = Zeroizing::new(format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        ));
        let mut vault_fields: Vec<(String, Zeroizing<String>)> =
            Vec::with_capacity(checked.secrets.len() + 1);
        vault_fields.push((VAULT_HUB_TOKEN_KEY.to_string(), token.clone()));
        for (k, v) in checked.secrets {
            vault_fields.push((k, v));
        }
        let port = run::free_port()?;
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
            id: uuid::Uuid::new_v4().simple().to_string(),
            store: store.into(),
            plugin: plugin.into(),
            ws: who.ws.clone(),
            me: who.me.clone(),
            port,
            config: checked.plain,
            secret_item: Some(secret_item.clone()),
            connection: None,
            created: now(),
        };
        let dir = self.instance_dir(&inst.id);
        if let Err(e) = write_json(&dir.join("instance.json"), &inst) {
            self.destroy_secret_item(&inst.ws, &inst.me, &secret_item)
                .await;
            self.drop_instance(&inst.id).await;
            return Err(e.into());
        }
        if let (Some(comp), Some(comp_vals)) = (&ver.companion, per_instance_companion_values) {
            let cdir = self.instance_companion_dir(&inst.id);
            let runner_id = companion::instance_runner_id(&inst.id);
            let (cstate, _) = match self
                .provision_companion_state(who, store, plugin, comp, &cdir, runner_id, comp_vals)
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    self.drop_instance(&inst.id).await;
                    return Err(e);
                }
            };
            if let Err(detail) = self
                .start_and_probe_companion(
                    &cstate,
                    cdir,
                    comp,
                    companion::COMPANION_READY_WITHIN,
                    false,
                )
                .await
            {
                companion::record_lifecycle_metric(plugin, &comp.id, "start", "error");
                self.drop_instance(&inst.id).await;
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
        if let Err(why) = self.0.runner.ready(&inst.id, inst.port, READY_WITHIN).await {
            let tail = run::log_tail(&dir, 5);
            self.drop_instance(&inst.id).await;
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
        let fields: BTreeMap<String, Zeroizing<String>> = [
            (
                steve_channels::adapters::ext_ws::URL.to_string(),
                Zeroizing::new(format!("ws://127.0.0.1:{}/ws", inst.port)),
            ),
            (steve_channels::adapters::ext_ws::TOKEN.to_string(), token),
        ]
        .into();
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
            .create(who, adapter, &fields, Value::Object(conn_config))
            .await
        {
            Ok(c) => c,
            Err(e) => {
                self.drop_instance(&inst.id).await;
                return Err(Refused::Connection(Box::new(e)));
            }
        };
        // the same account connected again is the same connection: the instance before it goes
        self.replace_connection_instances(who, &inst.id, &conn.id)
            .await;
        inst.connection = Some(conn.id.clone());
        if let Err(e) = write_json(&dir.join("instance.json"), &inst) {
            tracing::error!(instance = %inst.id, "plugin instance not recorded: {e}");
        }
        self.audit(
            &who.ws,
            &who.me,
            audit::PluginAuditEvent::InstanceStart(audit::InstanceStartDetail {
                plugin: plugin.to_owned(),
                store: store.to_owned(),
                version: ver.version.clone(),
                instance: inst.id.clone(),
                connection: conn.id.clone(),
            }),
        )
        .await;
        tracing::info!(store, plugin, connection = %conn.id, "plugin connected");
        Ok(json!({"instance": inst.id, "connection": conn.id}))
    }

    /// Running `(plugin_id, pid)` pairs across all supervised plugin and companion processes,
    /// for process resource metrics.
    pub fn running_pids(&self) -> Vec<(String, u32)> {
        self.0.runner.running_pids()
    }

    /// Brings the processes in line with the instances and companion daemons on disk: every
    /// configured shared companion runs, every instance whose connection still exists runs
    /// (with its per-instance companion if any), one whose connection was disconnected is removed
    /// with its data, and so is one a connect left behind unfinished.
    pub async fn reconcile(&self, modules: &Modules) {
        for st in self.shared_daemons() {
            if st.secret_item.is_none() {
                continue;
            }
            if let Some(done) = self.installed(&st.store, &st.plugin)
                && let Some(comp) = done.current.version.companion
                && comp.scope == CompanionScope::Shared
            {
                let ddir = self.daemon_dir(&st.store, &st.plugin);
                self.0
                    .runner
                    .ensure(self.companion_spec(&st, ddir, comp.args));
            } else {
                self.0.runner.stop(&st.id).await;
            }
        }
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
                tracing::info!(instance = %i.id, plugin = %i.plugin, "plugin instance removed");
                self.drop_instance(&i.id).await;
                if let Some(comp) = inst_comp {
                    companion::record_lifecycle_metric(&i.plugin, &comp.companion, "stop", "ok");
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
                if let Some(done) = self.installed(&i.store, &i.plugin)
                    && let Some(comp) = done.current.version.companion
                    && comp.scope == CompanionScope::PerInstance
                {
                    let cdir = self.instance_companion_dir(&i.id);
                    if let Some(cst) = self
                        .companion_state(&cdir)
                        .filter(|s| s.secret_item.is_some())
                    {
                        self.0
                            .runner
                            .ensure(self.companion_spec(&cst, cdir, comp.args));
                    }
                }
                self.0.runner.ensure(self.spec(&i));
            }
        }
    }

    /// Rehydrates plugin binaries listed in `installed.lock.json` that are absent under
    /// `plugins/installed/` (e.g. after restoring a backup that intentionally excludes binaries),
    /// verifying each archive against the locked `current_sha256`, preserving restored instance
    /// and companion `data/` directories, and restarting restored companions and active instances.
    pub async fn restore_from_lockfile(&self) -> LockRestoreReport {
        let mut report = LockRestoreReport::default();
        for lp in self.missing_locked_plugins() {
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
                Err(err) => {
                    record_lifecycle_metric(&lp.id, "restore", "error");
                    tracing::warn!(
                        store = %lp.store,
                        plugin = %lp.id,
                        version = %lp.current_version,
                        "plugin restore from installed.lock.json failed: {err:#}"
                    );
                    report.failed.push((lp.store, lp.id, format!("{err:#}")));
                }
            }
        }
        report
    }

    async fn restore_locked_entry(&self, lp: &LockedPlugin) -> Result<bool> {
        let _g = self.0.change.lock().await;
        if self.installed(&lp.store, &lp.id).is_some() {
            return Ok(false);
        }
        let mut rec = self
            .store(&lp.store)
            .map_err(Refused::into_anyhow)
            .with_context(|| format!("store {} unavailable", lp.store))?;
        let has_locked = rec
            .index
            .as_ref()
            .and_then(|idx| idx.plugins.iter().find(|p| p.id == lp.id))
            .and_then(|p| p.version(&lp.current_version))
            .is_some();
        if !has_locked {
            if let Ok(Some(updated)) = self.sync_one_locked(&lp.store, true).await {
                rec = updated;
            }
        }
        let p = rec
            .index
            .as_ref()
            .and_then(|idx| idx.plugins.iter().find(|p| p.id == lp.id))
            .ok_or_else(|| anyhow!("plugin {} not found in store {}", lp.id, lp.store))?;
        let target_ver = p.version(&lp.current_version).ok_or_else(|| {
            anyhow!(
                "version {} of {}/{} not found in store index",
                lp.current_version,
                lp.store,
                lp.id
            )
        })?;
        if let Some(reason) = target_ver.unsupported(&p.kind, self.hub_version()) {
            anyhow::bail!(
                "locked {}/{}@{} is unsupported on this Hub ({reason})",
                lp.store,
                lp.id,
                lp.current_version
            );
        }
        let artifact = target_ver.artifact(self.target()).ok_or_else(|| {
            anyhow!(
                "no build for {} of {}/{}@{}",
                self.target(),
                lp.store,
                lp.id,
                lp.current_version
            )
        })?;
        if !artifact.sha256.eq_ignore_ascii_case(&lp.current_sha256) {
            anyhow::bail!(
                "locked sha256 mismatch for {}/{}@{}: lockfile has {}, store index has {}",
                lp.store,
                lp.id,
                lp.current_version,
                lp.current_sha256,
                artifact.sha256
            );
        }
        let address = Address::parse(&rec.address).map_err(|e| anyhow!("{e}"))?;
        let at = address
            .artifact_location(&artifact.url)
            .map_err(|e| anyhow!("{e}"))?;
        let bearer = self
            .store_bearer(&rec)
            .await
            .map_err(Refused::into_anyhow)?;
        let dir = self.plugin_dir(&lp.store, &lp.id);
        let extras = target_ver.extra_executables();
        install::install(
            &self.0.client,
            InstallArgs {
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
            },
        )
        .await?;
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
        write_json(&dir.join("installed.json"), &done)?;
        self.write_lockfile_without(None)?;

        let active: Vec<Instance> = self
            .instances()
            .into_iter()
            .filter(|i| i.store == lp.store && i.plugin == lp.id && i.connection.is_some())
            .collect();
        if let Some(comp) = &done.current.version.companion {
            match comp.scope {
                CompanionScope::Shared => {
                    let ddir = self.daemon_dir(&lp.store, &lp.id);
                    if let Some(st) = self
                        .realign_companion_state(&ddir, comp)
                        .map_err(Refused::into_anyhow)?
                    {
                        if let Err(detail) = self
                            .start_and_probe_companion(
                                &st,
                                ddir,
                                comp,
                                self.0.upgrade_ready_within,
                                true,
                            )
                            .await
                        {
                            tracing::warn!(
                                store = %lp.store,
                                plugin = %lp.id,
                                companion = %comp.id,
                                "restored shared companion failed readiness: {detail}"
                            );
                        }
                    }
                }
                CompanionScope::PerInstance => {
                    for i in &active {
                        let ddir = self.instance_companion_dir(&i.id);
                        if let Some(st) = self
                            .realign_companion_state(&ddir, comp)
                            .map_err(Refused::into_anyhow)?
                        {
                            if let Err(detail) = self
                                .start_and_probe_companion(
                                    &st,
                                    ddir,
                                    comp,
                                    self.0.upgrade_ready_within,
                                    true,
                                )
                                .await
                            {
                                tracing::warn!(
                                    store = %lp.store,
                                    plugin = %lp.id,
                                    instance = %i.id,
                                    companion = %comp.id,
                                    "restored per-instance companion failed readiness: {detail}"
                                );
                            }
                        }
                    }
                }
            }
        }
        for i in &active {
            self.0.runner.restart(self.spec(i)).await;
        }
        Ok(true)
    }

    /// The job the Hub runs: reconciles now, whenever a connection changes (`events`, the bus's
    /// `connection` events), every 20 seconds, and auto-syncs plugin libraries after startup and
    /// every 6 hours with ETag conditional requests.
    pub async fn supervise(
        self,
        modules: Modules,
        mut events: tokio::sync::mpsc::Receiver<steve_types::Notification>,
    ) {
        struct Scope(run::Runner);
        impl Drop for Scope {
            fn drop(&mut self) {
                self.0.cancel_all();
            }
        }
        let _scope = Scope(self.0.runner.clone());
        let mut open = true;
        let mut did_startup_sync = false;
        let mut next_sync = tokio::time::Instant::now() + STORE_SYNC_STARTUP_DELAY;
        if !self.missing_locked_plugins().is_empty() {
            steve_runtime::round("plugins.restore_lock", self.restore_from_lockfile()).await;
        }
        loop {
            steve_runtime::round("plugins.supervise", self.reconcile(&modules)).await;
            if self.0.auto_sync.load(Ordering::Relaxed) && tokio::time::Instant::now() >= next_sync
            {
                let only_unread = !did_startup_sync;
                did_startup_sync = true;
                next_sync = tokio::time::Instant::now() + STORE_SYNC_INTERVAL;
                steve_runtime::round("plugins.store_sync", self.sync_stores(only_unread)).await;
            }
            let wait = Duration::from_secs(20);
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = tokio::time::sleep_until(next_sync), if self.0.auto_sync.load(Ordering::Relaxed) => {}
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
    /// cache info) and the caller's own instances. Addresses and read errors are the owner's to
    /// see (a directory library's address is a path on the Hub's machine).
    pub fn list(&self, who: &Caller, owner: bool) -> Result<Value> {
        let started = Instant::now();
        let result = self.list_inner(who, owner);
        metrics::counter!(
            "steve_plugins_list_queries_total",
            "result" => if result.is_ok() { "ok" } else { "error" }
        )
        .increment(1);
        metrics::histogram!("steve_plugins_list_duration_seconds")
            .record(started.elapsed().as_secs_f64());
        result
    }

    fn list_inner(&self, who: &Caller, owner: bool) -> Result<Value> {
        let instances = self.instances();
        let hub_ver = self.hub_version();
        let caller_conn_ids: Vec<&str> = instances
            .iter()
            .filter(|i| i.ws == who.ws && i.me == who.me)
            .filter_map(|i| i.connection.as_deref())
            .collect();
        let conn_facts =
            summary::collect_connection_facts(&self.0.store, &who.ws, &caller_conn_ids);
        let mut stores = Vec::new();
        for s in self.stores()? {
            let mut plugins: Vec<Value> = Vec::new();
            let listed: Vec<&Plugin> = s.index.iter().flat_map(|i| &i.plugins).collect();
            let installed = self.installed_in(&s.id);
            let entry = |p: &Plugin, listed: bool| {
                let done = installed.iter().find(|d| d.current.plugin.id == p.id);
                let compat = p.compatible_version(hub_ver);
                let shown = compat.unwrap_or_else(|| p.latest_version());
                let mine_instances: Vec<&Instance> = instances
                    .iter()
                    .filter(|i| {
                        i.store == s.id && i.plugin == p.id && i.ws == who.ws && i.me == who.me
                    })
                    .collect();
                let mut per_conn_linked: Vec<&[summary::LinkedSummary]> = Vec::new();
                let mine: Vec<Value> = mine_instances
                    .iter()
                    .map(|i| {
                        let facts = i.connection.as_deref().and_then(|cid| conn_facts.get(cid));
                        let linked = facts.map(|f| f.linked.as_slice()).unwrap_or(&[]);
                        if !linked.is_empty() {
                            per_conn_linked.push(linked);
                        }
                        let mut item = json!({
                            "instance": i.id,
                            "connection": i.connection,
                            "status": self.status(&i.id),
                            "linked": linked,
                        });
                        if let Some(name) = facts.and_then(|f| f.account_name.as_deref()) {
                            item["account_name"] = json!(name);
                        }
                        if self
                            .companion_state(&self.instance_companion_dir(&i.id))
                            .is_some()
                        {
                            item["companion_status"] =
                                json!(self.status(&companion::instance_runner_id(&i.id)));
                        }
                        item
                    })
                    .collect();
                let linked_totals = summary::aggregate_linked_totals(per_conn_linked);
                let domains = summary::domains_of_plugin(&p.capabilities, &linked_totals);
                let versions: Vec<Value> = p
                    .versions
                    .iter()
                    .map(|v| {
                        json!({
                            "version": v.version,
                            "released_at": v.released_at,
                            "protocol": v.protocol,
                            "min_hub": v.min_hub,
                            "changelog": v.changelog,
                            "compatible": v.unsupported(&p.kind, hub_ver).is_none(),
                            "available": v.artifact(self.target()).is_some(),
                            "has_companion": v.companion.is_some(),
                        })
                    })
                    .collect();
                let update = done.is_some_and(|d| {
                    listed && compat.is_some_and(|cv| cv.semver() > d.current.version.semver())
                });
                let installed_view = done.map(|d| {
                    let mut data_dirs: Vec<PathBuf> =
                        vec![self.daemon_dir(&s.id, &p.id).join("data")];
                    for inst in &mine_instances {
                        data_dirs.push(self.instance_dir(&inst.id).join("data"));
                        data_dirs.push(self.instance_companion_dir(&inst.id).join("data"));
                    }
                    let data_refs: Vec<&Path> = data_dirs.iter().map(PathBuf::as_path).collect();
                    let private_data_bytes = summary::measure_private_data_bytes(&data_refs);
                    let companion_view = d.current.version.companion.as_ref().map(|comp| {
                        match comp.scope {
                            CompanionScope::Shared => {
                                let st = self
                                    .shared_companion_state(&s.id, &p.id)
                                    .filter(|c| c.secret_item.is_some());
                                let mut obj = json!({
                                    "id": comp.id,
                                    "scope": companion::scope_code(comp.scope),
                                    "configured": st.is_some(),
                                    "config": comp.config,
                                    "status": self.status(&companion::shared_runner_id(&s.id, &p.id)),
                                });
                                if owner
                                    && let Some(c) = st.as_ref()
                                {
                                    obj["endpoint"] = json!(companion::endpoint(c));
                                }
                                obj
                            }
                            CompanionScope::PerInstance => json!({
                                "id": comp.id,
                                "scope": companion::scope_code(comp.scope),
                                "configured": false,
                                "config": comp.config,
                            }),
                        }
                    });
                    json!({
                        "version": d.current.version.version,
                        "previous_version": d.previous.as_ref().map(|pv| &pv.version.version),
                        "installed": d.current.installed,
                        "config": d.current.version.config,
                        "has_companion": d.current.version.companion.is_some(),
                        "companion": companion_view,
                        "private_data_bytes": private_data_bytes,
                    })
                });
                json!({
                    "id": p.id,
                    "name": p.name,
                    "summary": p.summary,
                    "kind": p.kind,
                    "platform": p.platform,
                    "platform_name": p.platform_name,
                    "identities": p.identities,
                    "capabilities": p.capabilities,
                    "domains": domains,
                    "linked_totals": linked_totals,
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
                })
            };
            for p in &listed {
                plugins.push(entry(p, true));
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
                    plugins.push(entry(&synthetic, false));
                }
            }
            let mut v = json!({
                "id": s.id,
                "name": s.index.as_ref().map(|i| &i.name),
                "updated_at": s.index.as_ref().and_then(|i| i.updated_at),
                "checked": s.checked,
                "official": s.address == OFFICIAL_LIBRARY,
                "private": s.private,
                "plugins": plugins,
            });
            if owner {
                v["address"] = json!(s.address);
                v["error"] = json!(s.error);
            } else {
                v["failed"] = json!(s.error.is_some());
            }
            stores.push(v);
        }
        Ok(json!({
            "target": self.target(),
            "owner": owner,
            "stores": stores,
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
        serde_json::from_slice(&std::fs::read(file)?).context("the theme manifest is not JSON")?;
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

fn connection_exists(modules: &Modules, id: &str) -> Result<bool, steve_store::StoreError> {
    modules
        .store
        .read(|r| steve_store::connections::exists(r, id))
}

#[cfg(test)]
mod tests;
