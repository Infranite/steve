//! A plugin library's address and its index (`steve-store.json`, format v2): what the Hub reads
//! to know which plugins a library offers, what capabilities and versions they publish, and
//! whether a plugin bundles a Hub-managed companion upstream daemon.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use steve_channels::adapters::ext_ws::wire::Identity;

/// The index file's name at the root of a library.
pub const INDEX_FILE: &str = "steve-store.json";
/// The index format this Hub reads (v2; no v1 fallback).
pub const STORE_FORMAT: u32 = 2;

/// Canonical plugin kinds.
pub const KIND_PROVIDER: &str = "provider";
pub const KIND_DRIVER: &str = "driver";
pub const KIND_THEME: &str = "theme";

/// Single integer protocol versions supported by this Hub per kind.
/// Provider plugins speak `channel.v2` over Hub-allocated `0600` Unix Domain Sockets (`protocol: 2`).
pub const PROVIDER_PROTOCOL: u32 = 2;
pub const DRIVER_PROTOCOL: u32 = 1;
pub const THEME_PROTOCOL: u32 = 1;

/// The artifact key of an archive that is the same on every machine (a theme is pure data).
pub const ANY_TARGET: &str = "any";

pub const MAX_INDEX_BYTES: usize = 1024 * 1024;
const MAX_PLUGINS: usize = 200;
const MAX_VERSIONS: usize = 5;
const MAX_FIELDS: usize = 20;
const MAX_CAPABILITIES: usize = 64;
const MAX_CAP_ID_BYTES: usize = 64;
const MAX_CHANGELOG_BYTES: usize = 2000;
const MAX_REVOKE_HINT_BYTES: usize = 256;
const MAX_COMPANION_ARGS: usize = 16;
const MAX_COMPANION_ARG_BYTES: usize = 256;
const MAX_SOCKET_NAME_BYTES: usize = 80;
const MAX_HEALTH_PATH_BYTES: usize = 128;
/// Maximum byte length of a SemVer string (`version`, `latest`, `min_hub`) in a store index.
pub(super) const MAX_VERSION_BYTES: usize = 64;
const MAX_ARCHIVE_BYTES_DECL: u64 = super::install::MAX_ARCHIVE_BYTES;

fn is_forbidden_hint_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}'
                | '\u{200E}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

/// Where a library is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Address {
    /// A repository on GitHub: the index is the file at the root of its default branch.
    GitHub { owner: String, repo: String },
    /// The index file itself, over HTTPS (plain HTTP only on this machine).
    Url(String),
    /// A directory on the Hub's machine with the index file in it.
    Dir(PathBuf),
}

pub(super) fn loopback_http(url: &reqwest::Url) -> bool {
    url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
}

pub(super) fn bearer_scheme_allowed(url: &reqwest::Url, allow_loopback_http: bool) -> bool {
    url.scheme() == "https" || (allow_loopback_http && loopback_http(url))
}

fn name_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && !s.starts_with('.')
}

impl Address {
    /// What a person typed: `https://github.com/<owner>/<repo>`, `<owner>/<repo>`, the HTTPS
    /// address of an index file, or an absolute directory.
    pub fn parse(input: &str) -> Result<Address> {
        let s = input.trim();
        if s.is_empty() || s.len() > 500 || s.chars().any(char::is_control) {
            bail!("not a library address")
        }
        if s.starts_with('/') {
            return Ok(Address::Dir(PathBuf::from(s.trim_end_matches('/'))));
        }
        if !s.contains("://") {
            if let Some((owner, repo)) = s.split_once('/')
                && name_ok(owner)
                && name_ok(repo)
            {
                return Ok(Address::GitHub {
                    owner: owner.into(),
                    repo: repo.into(),
                });
            }
            bail!("not a library address")
        }
        let url = reqwest::Url::parse(s).context("not a library address")?;
        if !url.username().is_empty() || url.password().is_some() || url.query().is_some() {
            bail!("a library address carries no credential and no query")
        }
        if url.scheme() != "https" && !loopback_http(&url) {
            bail!("a library address is https://")
        }
        super::install::check_store_address_url(&url)?;
        if url.host_str() == Some("github.com") {
            let parts: Vec<&str> = url.path().trim_matches('/').split('/').collect();
            if let [owner, repo] = parts[..] {
                let repo = repo.strip_suffix(".git").unwrap_or(repo);
                if name_ok(owner) && name_ok(repo) {
                    return Ok(Address::GitHub {
                        owner: owner.into(),
                        repo: repo.into(),
                    });
                }
            }
            bail!("a GitHub library address is https://github.com/<owner>/<repo>")
        }
        if !url.path().ends_with(".json") {
            bail!("the address of a library that is not on GitHub is its index file (….json)")
        }
        Ok(Address::Url(url.to_string()))
    }

    /// Whether this library is a local loopback `http://127.0.0.1` or `http://[::1]` test/dev store.
    pub fn is_loopback_http(&self) -> bool {
        matches!(self, Address::Url(u) if reqwest::Url::parse(u).is_ok_and(|url| loopback_http(&url)))
    }

    /// Whether a bearer token may be attached when fetching this library's index and artifacts.
    /// Production builds strictly require `https://` (or GitHub); plain `http://127.0.0.1` /
    /// `http://[::1]` is permitted only under `cfg(test)`.
    pub fn supports_bearer_auth(&self) -> bool {
        self.supports_bearer_auth_with_loopback(cfg!(test))
    }

    pub(super) fn supports_bearer_auth_with_loopback(&self, allow_loopback_http: bool) -> bool {
        match self {
            Address::GitHub { .. } => true,
            Address::Url(u) => reqwest::Url::parse(u)
                .is_ok_and(|url| bearer_scheme_allowed(&url, allow_loopback_http)),
            Address::Dir(_) => false,
        }
    }

    /// As it is stored and shown.
    pub fn display(&self) -> String {
        match self {
            Address::GitHub { owner, repo } => format!("https://github.com/{owner}/{repo}"),
            Address::Url(u) => u.clone(),
            Address::Dir(d) => d.display().to_string(),
        }
    }

    /// Where the index is read from (a URL, or a file for [`Address::Dir`]).
    pub fn index_location(&self) -> Location {
        match self {
            Address::GitHub { owner, repo } => Location::Url(format!(
                "https://raw.githubusercontent.com/{owner}/{repo}/HEAD/{INDEX_FILE}"
            )),
            Address::Url(u) => Location::Url(u.clone()),
            Address::Dir(d) => Location::File(d.join(INDEX_FILE)),
        }
    }

    /// A short id for the library on this Hub, from its address: lowercase letters, digits, `-`.
    pub fn slug(&self) -> String {
        let raw = match self {
            Address::GitHub { owner, repo } => format!("{owner}-{repo}"),
            Address::Url(u) => reqwest::Url::parse(u)
                .ok()
                .and_then(|u| u.host_str().map(str::to_owned))
                .unwrap_or_else(|| "library".into()),
            Address::Dir(d) => d
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "local".into()),
        };
        let mut out = String::new();
        for c in raw.chars().flat_map(char::to_lowercase) {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                out.push(c)
            } else if !out.ends_with('-') {
                out.push('-')
            }
        }
        let out = out.trim_matches('-');
        let out: String = out.chars().take(40).collect();
        if out.is_empty() {
            "library".into()
        } else {
            out
        }
    }

    /// Where an artifact named in the index is: an absolute `https://` address, or a path relative
    /// to the index (the only form a directory library has, and it stays inside the directory).
    pub fn artifact_location(&self, reference: &str) -> Result<Location> {
        if reference.contains("://") {
            let url = reqwest::Url::parse(reference).context("artifact address")?;
            if !url.username().is_empty() || url.password().is_some() {
                bail!("an artifact address carries no credential")
            }
            if url.scheme() != "https" && !(self.is_loopback_http() && loopback_http(&url)) {
                bail!("an artifact address is https://")
            }
            if matches!(self, Address::Dir(_)) {
                // a directory library is self-contained: what it installs is what is in it
                bail!("a directory library names its artifacts by relative path")
            }
            super::install::check_artifact_url(self, &url)?;
            return Ok(Location::Url(url.to_string()));
        }
        let rel = Path::new(reference);
        if reference.is_empty()
            || reference.contains(':')
            || reference.contains('\\')
            || rel.is_absolute()
            || rel
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            bail!("artifact path {reference:?} leaves the library")
        }
        match self.index_location() {
            Location::File(index) => Ok(Location::File(
                index.parent().context("index has no directory")?.join(rel),
            )),
            Location::Url(index) => {
                let joined = reqwest::Url::parse(&index)?.join(reference)?;
                super::install::check_artifact_url(self, &joined)?;
                Ok(Location::Url(joined.to_string()))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    Url(String),
    File(PathBuf),
}

/// Text a library gives in one language, or per language (`{"en": "…", "zh-CN": "…"}`); the client
/// picks the reader's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Text {
    One(String),
    ByLanguage(BTreeMap<String, String>),
}

impl Text {
    fn ok(&self, max: usize) -> bool {
        let one = |s: &String| !s.trim().is_empty() && s.len() <= max;
        match self {
            Text::One(s) => one(s),
            Text::ByLanguage(m) => !m.is_empty() && m.len() <= 20 && m.values().all(one),
        }
    }

    /// English, else whatever there is: for logs and for names the Hub itself stores.
    pub fn plain(&self) -> &str {
        match self {
            Text::One(s) => s,
            Text::ByLanguage(m) => m
                .get("en")
                .or_else(|| m.values().next())
                .map(String::as_str)
                .unwrap_or_default(),
        }
    }
}

/// One setting a person fills in when connecting a plugin or configuring its companion daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Field {
    pub key: String,
    pub label: Text,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<Text>,
    /// Stored exclusively in the system Vault; never written to disk or shown again once entered.
    #[serde(default)]
    pub secret: bool,
    #[serde(default = "yes")]
    pub required: bool,
}

fn yes() -> bool {
    true
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Risk tier declared for a static capability; drives default opt-in safety rules in the Hub.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityRisk {
    #[default]
    Read,
    Write,
    ActAsUser,
}

/// Platform-agnostic static capability declaration published in the store index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityDecl {
    /// Standard domain-prefixed identifier (e.g. `im.receive`, `im.send`, `calendar.read`).
    pub id: String,
    #[serde(default)]
    pub risk: CapabilityRisk,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<Text>,
}

/// Process lifetime scope of a plugin-bundled companion upstream daemon.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompanionScope {
    /// One Hub-managed daemon shared by all instances of the installed plugin.
    #[default]
    Shared,
    /// One Hub-managed daemon co-located per connected plugin instance.
    PerInstance,
}

fn default_companion_socket() -> String {
    "companion.sock".to_string()
}

/// Readiness probe used by the Hub to confirm a bundled companion daemon is healthy before
/// starting dependent plugin instances or committing an upgrade.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CompanionHealth {
    /// Daemon listens on a Unix domain socket inside its runtime directory.
    UnixSocket {
        #[serde(default = "default_companion_socket")]
        socket: String,
    },
    /// Daemon answers HTTP 2xx at `127.0.0.1:<port><path>`.
    Http { path: String },
}

/// Optional bundled upstream daemon packaged inside the same plugin archive and installed,
/// upgraded, and rolled back atomically alongside the plugin executable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompanionSpec {
    /// Stable daemon id within the plugin (`id_ok`, e.g. `"gateway"`).
    pub id: String,
    /// Executable path relative to the unpacked archive root (`entry_ok`).
    pub entry: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default)]
    pub scope: CompanionScope,
    pub health: CompanionHealth,
    /// Settings for the companion daemon; `secret: true` fields are stored in the system Vault.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config: Vec<Field>,
    /// Whether this companion daemon's private `data/` directory should be included in unified
    /// backups. Defaults to `false` (fail-closed): upstream sync gateways whose local cache/data
    /// can be re-fetched from the remote service leave this unset or `false` so only `daemon.json`
    /// configuration metadata and Vault secrets are backed up; companions with irreplaceable local
    /// state opt in with `true`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub backup_data: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    /// `https://…`, or a path relative to the index.
    pub url: String,
    /// Of the archive, 64 hex digits.
    pub sha256: String,
    /// Optional declared archive byte size; verified during download when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

/// One immutable published version of a plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginVersion {
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_at: Option<u64>,
    /// Single integer run-contract protocol version (e.g. `1` or `2`).
    pub protocol: u32,
    /// Optional minimum Hub SemVer required to run this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_hub: Option<String>,
    /// Executable (provider/driver) or manifest file (theme), relative to the unpacked archive root.
    pub entry: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changelog: Option<Text>,
    #[serde(default)]
    pub config: Vec<Field>,
    /// Optional bundled upstream daemon installed and supervised with this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion: Option<CompanionSpec>,
    /// By the target the Hub was built for (`aarch64-apple-darwin`, …, or `any` for pure data).
    #[serde(default)]
    pub artifacts: BTreeMap<String, Artifact>,
}

impl PluginVersion {
    pub fn semver(&self) -> semver::Version {
        semver::Version::parse(&self.version).unwrap_or_else(|_| semver::Version::new(0, 0, 0))
    }

    /// The archive for a Hub built for `target`: its own, else one for [`ANY_TARGET`].
    pub fn artifact(&self, target: &str) -> Option<&Artifact> {
        self.artifacts
            .get(target)
            .or_else(|| self.artifacts.get(ANY_TARGET))
    }

    /// Why this Hub cannot run this version of `kind`, when it cannot.
    pub fn unsupported(
        &self,
        kind: &str,
        hub_version: Option<&semver::Version>,
    ) -> Option<&'static str> {
        let supported_protocol = match kind {
            KIND_PROVIDER => PROVIDER_PROTOCOL,
            KIND_DRIVER => DRIVER_PROTOCOL,
            KIND_THEME => THEME_PROTOCOL,
            _ => return Some("kind"),
        };
        match self.protocol.cmp(&supported_protocol) {
            std::cmp::Ordering::Less => return Some("protocol_retired"),
            std::cmp::Ordering::Greater => return Some("protocol_newer"),
            std::cmp::Ordering::Equal => {}
        }
        if let (Some(min_raw), Some(hv)) = (self.min_hub.as_deref(), hub_version)
            && let Ok(min_ver) = semver::Version::parse(min_raw)
            && hv < &min_ver
        {
            return Some("min_hub");
        }
        None
    }

    /// Whether `entry` (and optional `companion.entry`) must be marked executable on unpack.
    pub fn extra_executables(&self) -> Vec<&str> {
        self.companion
            .as_ref()
            .map(|c| vec![c.entry.as_str()])
            .unwrap_or_default()
    }
}

/// Plugin metadata shared across all versions (stored in `installed.json` without duplicating
/// the store's full version history).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginMeta {
    pub id: String,
    pub kind: String,
    pub name: Text,
    pub summary: Text,
    /// Canonical platform identifier for `provider` plugins (opaque `id_ok`, zero Hub hardcoding).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_name: Option<Text>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identities: Vec<Identity>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<CapabilityDecl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoke_hint: Option<String>,
}

impl PluginMeta {
    /// Whether this plugin kind connects user/bot accounts via the external provider runtime.
    pub fn runs(&self) -> bool {
        self.kind == KIND_PROVIDER
    }

    /// Whether this plugin kind ships an executable binary (`provider` or `driver`).
    pub fn is_executable(&self) -> bool {
        matches!(self.kind.as_str(), KIND_PROVIDER | KIND_DRIVER)
    }

    pub fn default_identity(&self) -> Identity {
        self.identities.first().copied().unwrap_or(Identity::Self_)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plugin {
    pub id: String,
    pub kind: String,
    pub name: Text,
    pub summary: Text,
    /// Canonical platform identifier required on `provider` plugins (e.g. `"example"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_name: Option<Text>,
    /// Supported connection identities (`["self"]`, `["bot"]`, or both) for `provider` plugins.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identities: Vec<Identity>,
    /// Static platform-agnostic capability declarations shown before installation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<CapabilityDecl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    /// Optional single-line operator instruction for revoking upstream credentials manually.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoke_hint: Option<String>,
    /// SemVer of the newest release listed in [`Self::versions`].
    pub latest: String,
    /// Up to 5 immutable published versions (supports rollback and Hub-compatible version matching).
    pub versions: Vec<PluginVersion>,
}

impl Plugin {
    pub fn meta(&self) -> PluginMeta {
        PluginMeta {
            id: self.id.clone(),
            kind: self.kind.clone(),
            name: self.name.clone(),
            summary: self.summary.clone(),
            platform: self.platform.clone(),
            platform_name: self.platform_name.clone(),
            identities: self.identities.clone(),
            capabilities: self.capabilities.clone(),
            homepage: self.homepage.clone(),
            revoke_hint: self.revoke_hint.clone(),
        }
    }

    /// Whether this plugin kind connects user/bot accounts via the external provider runtime.
    pub fn runs(&self) -> bool {
        self.kind == KIND_PROVIDER
    }

    /// Whether this plugin kind ships an executable binary (`provider` or `driver`).
    pub fn is_executable(&self) -> bool {
        matches!(self.kind.as_str(), KIND_PROVIDER | KIND_DRIVER)
    }

    pub fn version(&self, ver: &str) -> Option<&PluginVersion> {
        self.versions.iter().find(|v| v.version == ver)
    }

    /// The release named by `latest` (guaranteed present after [`parse`], `None` only on a
    /// manually constructed or corrupted struct with empty `versions`).
    pub fn latest_version(&self) -> Option<&PluginVersion> {
        self.version(&self.latest).or_else(|| self.versions.first())
    }

    /// Highest SemVer release in `versions` compatible with this Hub's protocol and version.
    pub fn compatible_version(
        &self,
        hub_version: Option<&semver::Version>,
    ) -> Option<&PluginVersion> {
        self.versions
            .iter()
            .filter(|v| v.unsupported(&self.kind, hub_version).is_none())
            .max_by_key(|v| v.semver())
    }

    /// Why this Hub cannot run any listed version of this plugin, when it cannot.
    pub fn unsupported(&self, hub_version: Option<&semver::Version>) -> Option<&'static str> {
        if !matches!(self.kind.as_str(), KIND_PROVIDER | KIND_DRIVER | KIND_THEME) {
            return Some("kind");
        }
        if self.compatible_version(hub_version).is_some() {
            return None;
        }
        self.latest_version().map_or(Some("protocol_retired"), |v| {
            v.unsupported(&self.kind, hub_version)
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    pub store: u32,
    pub name: Text,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<u64>,
    #[serde(default)]
    pub plugins: Vec<Plugin>,
}

/// A plugin, platform, setting, daemon or library id: a lowercase letter or digit, then up to 39
/// of those and `-` or `_`. Safe to use as a directory name.
pub fn id_ok(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 40
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_'))
}

fn cap_id_ok(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= MAX_CAP_ID_BYTES
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && !s.ends_with('.')
        && !s.contains("..")
        && b.iter().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'-' | b'_')
        })
}

pub(super) fn entry_ok(s: &str) -> bool {
    let p = Path::new(s);
    !s.is_empty()
        && s.len() <= 200
        && p.components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn socket_name_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_SOCKET_NAME_BYTES
        && !s.starts_with('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn health_path_ok(s: &str) -> bool {
    s.starts_with('/')
        && !s.starts_with("//")
        && !s.contains('\\')
        && s.len() <= MAX_HEALTH_PATH_BYTES
        && !s.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn check_fields(fields: &[Field], at: &dyn Fn(&str) -> String) -> Result<()> {
    if fields.len() > MAX_FIELDS {
        bail!(at("has too many settings"))
    }
    let mut keys = BTreeSet::new();
    for f in fields {
        if !id_ok(&f.key) || !keys.insert(f.key.as_str()) {
            bail!(at(&format!("setting {:?}", f.key)))
        }
        if !f.label.ok(100) || f.hint.as_ref().is_some_and(|h| !h.ok(300)) {
            bail!(at(&format!("setting {:?} needs a label", f.key)))
        }
    }
    Ok(())
}

fn check_companion(c: &CompanionSpec, at: &dyn Fn(&str) -> String) -> Result<()> {
    if !id_ok(&c.id) {
        bail!(at("its companion id is invalid"))
    }
    if !entry_ok(&c.entry) {
        bail!(at("its companion entry is a path inside the archive"))
    }
    if c.args.len() > MAX_COMPANION_ARGS
        || c.args
            .iter()
            .any(|a| a.len() > MAX_COMPANION_ARG_BYTES || a.chars().any(char::is_control))
    {
        bail!(at("its companion args are invalid"))
    }
    match &c.health {
        CompanionHealth::UnixSocket { socket } => {
            if !socket_name_ok(socket) {
                bail!(at("its companion unix socket name is invalid"))
            }
        }
        CompanionHealth::Http { path } => {
            if !health_path_ok(path) {
                bail!(at("its companion http health path must start with '/'"))
            }
        }
    }
    check_fields(&c.config, at)
}

/// Reads a v2 store index from JSON bytes, refusing one this Hub cannot be sure it understands.
/// A plugin of an unknown kind is kept (and listed as needing a newer Steve); a malformed index is
/// refused whole.
pub fn parse(bytes: &[u8]) -> Result<Index> {
    if bytes.len() > MAX_INDEX_BYTES {
        bail!("the index is larger than 1 MiB")
    }
    let head: serde_json::Value = serde_json::from_slice(bytes).context("the index is not JSON")?;
    parse_value(head)
}

/// Validates and decodes an already-parsed v2 store index JSON value without accepting v1 fields.
pub fn parse_value(head: serde_json::Value) -> Result<Index> {
    match head.get("store").and_then(serde_json::Value::as_u64) {
        Some(v) if v == u64::from(STORE_FORMAT) => {}
        Some(v) => bail!("the index is format {v}; this Steve reads format {STORE_FORMAT}"),
        None => bail!("the index does not say its format (\"store\")"),
    }
    let index: Index = serde_json::from_value(head).context("the index")?;
    if !index.name.ok(100) {
        bail!("the library has no name")
    }
    if index.plugins.len() > MAX_PLUGINS {
        bail!("the index lists more than {MAX_PLUGINS} plugins")
    }
    let mut seen = BTreeSet::new();
    for p in &index.plugins {
        let at = |what: &str| format!("plugin {:?}: {what}", p.id);
        if !id_ok(&p.id) {
            bail!(at("its id is lowercase letters, digits, '-' and '_'"))
        }
        if !seen.insert(p.id.as_str()) {
            bail!(at("listed twice"))
        }
        if !p.name.ok(100) || !p.summary.ok(500) {
            bail!(at("needs a name and a summary"))
        }
        if p.kind.is_empty() || p.kind.len() > 40 {
            bail!(at("needs a kind"))
        }
        if p.kind == KIND_PROVIDER {
            match p.platform.as_deref() {
                Some(platform) if id_ok(platform) => {}
                _ => bail!(at("a provider plugin requires a valid platform id")),
            }
            if p.identities.is_empty() {
                bail!(at("a provider plugin must declare at least one identity"))
            }
            let mut idents = BTreeSet::new();
            for id in &p.identities {
                let tag = match id {
                    Identity::Self_ => "self",
                    Identity::Bot => "bot",
                };
                if !idents.insert(tag) {
                    bail!(at("lists a duplicate identity"))
                }
            }
        } else if let Some(platform) = p.platform.as_deref()
            && !id_ok(platform)
        {
            bail!(at("its platform id is invalid"))
        }
        if let Some(pn) = &p.platform_name
            && !pn.ok(100)
        {
            bail!(at("its platform_name is invalid"))
        }
        if p.capabilities.len() > MAX_CAPABILITIES {
            bail!(at("declares too many capabilities"))
        }
        let mut caps = BTreeSet::new();
        for cap in &p.capabilities {
            if !cap_id_ok(&cap.id) || !caps.insert(cap.id.as_str()) {
                bail!(at(&format!("invalid or duplicate capability {:?}", cap.id)))
            }
            if let Some(label) = &cap.label
                && !label.ok(100)
            {
                bail!(at(&format!("capability {:?} label is invalid", cap.id)))
            }
        }
        if let Some(h) = &p.homepage
            && !(h.starts_with("https://") && h.len() <= 500)
        {
            bail!(at("its homepage is https://"))
        }
        if let Some(hint) = &p.revoke_hint {
            let trimmed = hint.trim();
            if trimmed.is_empty()
                || trimmed.len() > MAX_REVOKE_HINT_BYTES
                || trimmed.chars().any(is_forbidden_hint_char)
            {
                bail!(at(
                    "its revoke_hint must be non-empty single-line text up to 256 bytes without control or bidi characters"
                ))
            }
        }
        if p.latest.len() > MAX_VERSION_BYTES {
            bail!(at("latest version is too long"))
        }
        if semver::Version::parse(&p.latest).is_err() {
            bail!(at("its latest version is not a semantic version"))
        }
        if p.versions.is_empty() || p.versions.len() > MAX_VERSIONS {
            bail!(at(&format!(
                "must list between 1 and {MAX_VERSIONS} versions"
            )))
        }
        let mut seen_versions = BTreeSet::new();
        for v in &p.versions {
            if v.version.len() > MAX_VERSION_BYTES || semver::Version::parse(&v.version).is_err() {
                bail!(at(&format!(
                    "version {:?} is not a semantic version",
                    v.version
                )))
            }
            if !seen_versions.insert(v.version.as_str()) {
                bail!(at(&format!("version {:?} listed twice", v.version)))
            }
            if v.protocol == 0 {
                bail!(at(&format!(
                    "version {:?} needs a protocol >= 1",
                    v.version
                )))
            }
            if let Some(min_hub) = &v.min_hub
                && (min_hub.len() > MAX_VERSION_BYTES || semver::Version::parse(min_hub).is_err())
            {
                bail!(at(&format!(
                    "version {:?} min_hub is not a semantic version",
                    v.version
                )))
            }
            if !entry_ok(&v.entry) {
                bail!(at(&format!(
                    "version {:?} entry is a path inside the archive",
                    v.version
                )))
            }
            if let Some(cl) = &v.changelog
                && !cl.ok(MAX_CHANGELOG_BYTES)
            {
                bail!(at(&format!("version {:?} changelog is invalid", v.version)))
            }
            check_fields(&v.config, &at)?;
            if let Some(comp) = &v.companion {
                if p.kind == KIND_THEME {
                    bail!(at("a theme plugin cannot declare a companion daemon"))
                }
                check_companion(comp, &at)?;
            }
            for (target, a) in &v.artifacts {
                if target.is_empty() || target.len() > 80 {
                    bail!(at("an artifact without a target"))
                }
                if a.sha256.len() != 64 || !a.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                    bail!(at(&format!("the artifact for {target} needs a sha256")))
                }
                if a.url.is_empty() || a.url.len() > 1000 {
                    bail!(at(&format!("the artifact for {target} needs an address")))
                }
                if let Some(sz) = a.size_bytes
                    && (sz == 0 || sz > MAX_ARCHIVE_BYTES_DECL)
                {
                    bail!(at(&format!(
                        "the artifact size_bytes for {target} is out of bounds"
                    )))
                }
            }
        }
        if !seen_versions.contains(p.latest.as_str()) {
            bail!(at("its latest version is not present in versions"))
        }
    }
    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> serde_json::Value {
        serde_json::json!({
            "store": 2,
            "name": "Examples",
            "updated_at": 1796140800000u64,
            "plugins": [{
                "id": "echo",
                "kind": "provider",
                "platform": "example",
                "platform_name": {"en": "Example Chat", "zh-CN": "示例聊天"},
                "identities": ["self"],
                "name": {"en": "Echo", "zh-CN": "回声"},
                "summary": "Says it back",
                "capabilities": [
                    {"id": "im.receive", "risk": "read"},
                    {"id": "im.send", "risk": "act_as_user"}
                ],
                "latest": "0.2.0",
                "versions": [{
                    "version": "0.2.0",
                    "released_at": 1796140800000u64,
                    "protocol": PROVIDER_PROTOCOL,
                    "min_hub": "0.8.0",
                    "entry": "bin/echo",
                    "changelog": {"en": "Second release", "zh-CN": "第二个版本"},
                    "config": [
                        {"key": "address", "label": "Address"},
                        {"key": "token", "label": "Token", "secret": true}
                    ],
                    "artifacts": {
                        "aarch64-apple-darwin": {
                            "url": "echo-0.2.0.tar.gz",
                            "sha256": "0".repeat(64),
                            "size_bytes": 1024
                        }
                    }
                }]
            }]
        })
    }

    fn parsed(v: &serde_json::Value) -> Result<Index> {
        parse(&serde_json::to_vec(v).unwrap())
    }

    #[test]
    fn v1_indexes_are_refused_and_v2_parses_completely() {
        let mut v1 = sample();
        v1["store"] = 1.into();
        assert!(parsed(&v1).unwrap_err().to_string().contains("format 1"));

        let index = parsed(&sample()).unwrap();
        let p = &index.plugins[0];
        assert_eq!(p.kind, KIND_PROVIDER);
        assert_eq!(p.platform.as_deref(), Some("example"));
        assert_eq!(p.identities, vec![Identity::Self_]);
        assert_eq!(p.capabilities.len(), 2);
        assert_eq!(p.capabilities[1].risk, CapabilityRisk::ActAsUser);
        assert_eq!(p.latest_version().unwrap().version, "0.2.0");
        assert_eq!(p.unsupported(None), None);
        assert!(p.runs());
        assert!(p.is_executable());
    }

    #[test]
    fn compatible_version_selects_highest_matching_protocol_and_min_hub() {
        let mut v = sample();
        v["plugins"][0]["latest"] = "0.3.0".into();
        v["plugins"][0]["versions"] = serde_json::json!([
            {
                "version": "0.3.0",
                "protocol": PROVIDER_PROTOCOL + 1,
                "min_hub": "0.9.0",
                "entry": "bin/echo",
                "artifacts": {"aarch64-apple-darwin": {"url": "echo-0.3.0.tar.gz", "sha256": "2".repeat(64)}}
            },
            {
                "version": "0.2.0",
                "protocol": PROVIDER_PROTOCOL,
                "min_hub": "0.8.0",
                "entry": "bin/echo",
                "artifacts": {"aarch64-apple-darwin": {"url": "echo-0.2.0.tar.gz", "sha256": "1".repeat(64)}}
            },
            {
                "version": "0.1.0",
                "protocol": PROVIDER_PROTOCOL,
                "min_hub": "0.7.0",
                "entry": "bin/echo",
                "artifacts": {"aarch64-apple-darwin": {"url": "echo-0.1.0.tar.gz", "sha256": "0".repeat(64)}}
            }
        ]);
        let p = &parsed(&v).unwrap().plugins[0];
        let h08 = semver::Version::parse("0.8.5").unwrap();
        assert_eq!(p.compatible_version(Some(&h08)).unwrap().version, "0.2.0");
        assert_eq!(p.unsupported(Some(&h08)), None);

        let h07 = semver::Version::parse("0.7.5").unwrap();
        assert_eq!(p.compatible_version(Some(&h07)).unwrap().version, "0.1.0");

        let h06 = semver::Version::parse("0.6.0").unwrap();
        assert!(p.compatible_version(Some(&h06)).is_none());
        assert_eq!(p.unsupported(Some(&h06)), Some("protocol_newer"));

        // Legacy protocol: 1 provider plugins are rejected fail-closed after channel.v2 cutover.
        let mut legacy = sample();
        legacy["plugins"][0]["versions"][0]["protocol"] = 1.into();
        let legacy_p = &parsed(&legacy).unwrap().plugins[0];
        assert!(legacy_p.compatible_version(None).is_none());
        assert_eq!(legacy_p.unsupported(None), Some("protocol_retired"));
    }

    #[test]
    fn provider_driver_and_theme_kinds_and_companion_spec_are_validated() {
        // Companion daemon on provider
        let mut v = sample();
        v["plugins"][0]["versions"][0]["companion"] = serde_json::json!({
            "id": "gateway",
            "entry": "bin/echo-gateway",
            "args": ["--mode", "local"],
            "scope": "shared",
            "health": {"kind": "unix_socket", "socket": "gateway.sock"},
            "config": [{"key": "endpoint", "label": "Endpoint"}]
        });
        let p = &parsed(&v).unwrap().plugins[0];
        let comp = p.latest_version().unwrap().companion.as_ref().unwrap();
        assert_eq!(comp.id, "gateway");
        assert_eq!(comp.scope, CompanionScope::Shared);
        assert_eq!(
            comp.health,
            CompanionHealth::UnixSocket {
                socket: "gateway.sock".into()
            }
        );

        // Invalid companion paths are refused (including scheme-relative "//..." and backslash)
        v["plugins"][0]["versions"][0]["companion"]["entry"] = "../outside".into();
        assert!(parsed(&v).is_err());
        v["plugins"][0]["versions"][0]["companion"]["entry"] = "bin/echo-gateway".into();
        for bad_path in ["no-leading-slash", "//evil.example/health", "/\\evil"] {
            v["plugins"][0]["versions"][0]["companion"]["health"] =
                serde_json::json!({"kind": "http", "path": bad_path});
            assert!(parsed(&v).is_err(), "expected error for {bad_path:?}");
        }
        v["plugins"][0]["versions"][0]["companion"]["health"] =
            serde_json::json!({"kind": "http", "path": "/healthz"});
        assert!(parsed(&v).is_ok());

        // Driver kind is recognized and executable, not directly account-connectable
        let mut drv = sample();
        drv["plugins"][0]["kind"] = "driver".into();
        drv["plugins"][0]["platform"] = serde_json::Value::Null;
        drv["plugins"][0]["identities"] = serde_json::json!([]);
        drv["plugins"][0]["versions"][0]["protocol"] = 1.into();
        let d = &parsed(&drv).unwrap().plugins[0];
        assert!(!d.runs());
        assert!(d.is_executable());
        assert_eq!(d.unsupported(None), None);

        // Theme kind accepts `any` artifact and rejects companion daemon
        let mut th = sample();
        th["plugins"][0]["kind"] = "theme".into();
        th["plugins"][0]["platform"] = serde_json::Value::Null;
        th["plugins"][0]["identities"] = serde_json::json!([]);
        th["plugins"][0]["versions"][0]["protocol"] = 1.into();
        th["plugins"][0]["versions"][0]["entry"] = "theme.json".into();
        th["plugins"][0]["versions"][0]["artifacts"] =
            serde_json::json!({"any": {"url": "ocean.tar.gz", "sha256": "1".repeat(64)}});
        let t = &parsed(&th).unwrap().plugins[0];
        assert!(!t.runs());
        assert!(!t.is_executable());
        assert_eq!(t.unsupported(None), None);
        assert_eq!(
            t.latest_version()
                .unwrap()
                .artifact("x86_64-unknown-linux-gnu")
                .unwrap()
                .url,
            "ocean.tar.gz"
        );
        th["plugins"][0]["versions"][0]["companion"] = serde_json::json!({
            "id": "bad",
            "entry": "bin/bad",
            "health": {"kind": "http", "path": "/healthz"}
        });
        assert!(parsed(&th).is_err());

        // Unknown kind from newer Steve is kept and flagged unsupported
        let mut newer = sample();
        newer["plugins"][0]["kind"] = "tool".into();
        assert_eq!(
            parsed(&newer).unwrap().plugins[0].unsupported(None),
            Some("kind")
        );
    }

    #[test]
    fn an_address_is_a_github_repository_an_index_file_or_a_directory() {
        let gh = Address::GitHub {
            owner: "Infranite".into(),
            repo: "steve-extensions".into(),
        };
        for s in [
            "https://github.com/Infranite/steve-extensions",
            "https://github.com/Infranite/steve-extensions/",
            "https://github.com/Infranite/steve-extensions.git",
            " Infranite/steve-extensions ",
        ] {
            assert_eq!(Address::parse(s).unwrap(), gh, "{s}");
        }
        assert!(gh.supports_bearer_auth());
        assert_eq!(
            gh.index_location(),
            Location::Url(
                "https://raw.githubusercontent.com/Infranite/steve-extensions/HEAD/steve-store.json"
                    .into()
            )
        );
        assert_eq!(gh.slug(), "infranite-steve-extensions");
        let url = Address::parse("https://plugins.example/steve-store.json").unwrap();
        assert!(url.supports_bearer_auth());
        let dir = Address::parse("/srv/plugins/").unwrap();
        assert!(!dir.supports_bearer_auth());
        for bad in [
            "",
            "http://plugins.example/steve-store.json",
            "https://user:pw@plugins.example/steve-store.json",
            "https://plugins.example/steve-store.json?token=1",
            "https://plugins.example/",
            "https://github.com/Infranite",
            "relative/dir/deeper",
            "ftp://plugins.example/steve-store.json",
            "https://127.0.0.1/steve-store.json",
            "https://localhost/steve-store.json",
            "https://[::1]/steve-store.json",
            "https://169.254.169.254/steve-store.json",
            "https://[fd00:ec2::254]/steve-store.json",
            "https://[::ffff:169.254.169.254]/steve-store.json",
            "https://metadata.google.internal/steve-store.json",
        ] {
            assert!(Address::parse(bad).is_err(), "{bad}");
        }
        let loopback = Address::parse("http://127.0.0.1:8000/steve-store.json").unwrap();
        assert!(loopback.supports_bearer_auth_with_loopback(true));
        assert!(
            !loopback.supports_bearer_auth_with_loopback(false),
            "production builds must refuse bearer tokens on plaintext http://127.0.0.1 stores"
        );
        // Owner-configured self-hosted intranet HTTPS store is allowed (not loopback/metadata).
        assert!(Address::parse("https://192.168.1.50/steve-store.json").is_ok());
    }

    #[test]
    fn an_artifact_is_beside_the_index_or_at_an_https_address() {
        let dir = Address::Dir("/srv/plugins".into());
        assert_eq!(
            dir.artifact_location("dist/echo.tar.gz").unwrap(),
            Location::File("/srv/plugins/dist/echo.tar.gz".into())
        );
        for bad in [
            "../echo.tar.gz",
            "/etc/passwd",
            "",
            "https://plugins.example/echo.tar.gz",
            "http:169.254.169.254/echo.tar.gz",
            "dist\\echo.tar.gz",
            "//evil.example/echo.tar.gz",
        ] {
            assert!(dir.artifact_location(bad).is_err(), "{bad}");
        }
        let url = Address::Url("https://plugins.example/lib/steve-store.json".into());
        assert_eq!(
            url.artifact_location("echo.tar.gz").unwrap(),
            Location::Url("https://plugins.example/lib/echo.tar.gz".into())
        );
        assert_eq!(
            url.artifact_location("https://cdn.example/echo.tar.gz")
                .unwrap(),
            Location::Url("https://cdn.example/echo.tar.gz".into())
        );
        for bad in [
            "http://cdn.example/echo.tar.gz",
            "http://127.0.0.1:9000/echo.tar.gz",
            "https://127.0.0.1/echo.tar.gz",
            "https://169.254.169.254/latest/meta-data",
            "https://10.0.0.1/echo.tar.gz",
            "https://user:pass@cdn.example/echo.tar.gz",
            "http:169.254.169.254/foo",
            "https:evil.example/echo.tar.gz",
            "dist\\echo.tar.gz",
            "//evil.example/echo.tar.gz",
            "a:b.tar.gz",
        ] {
            assert!(url.artifact_location(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn malformed_v2_entries_are_refused() {
        let cases: [(&str, serde_json::Value); 6] = [
            ("id", "Echo".into()),
            ("latest", "9.9.9".into()),
            ("platform", serde_json::Value::Null),
            ("identities", serde_json::json!([])),
            ("homepage", "http://example.org".into()),
            ("capabilities", serde_json::json!([{"id": "BAD CAP"}])),
        ];
        for (key, value) in cases {
            let mut v = sample();
            v["plugins"][0][key] = value;
            assert!(parsed(&v).is_err(), "{key}");
        }

        // Duplicate plugin id
        let mut twice = sample();
        let again = twice["plugins"][0].clone();
        twice["plugins"].as_array_mut().unwrap().push(again);
        assert!(parsed(&twice).is_err());

        // Zero or > MAX_VERSIONS
        let mut empty_v = sample();
        empty_v["plugins"][0]["versions"] = serde_json::json!([]);
        assert!(parsed(&empty_v).is_err());

        // Invalid revoke_hint
        for bad in [
            "",
            "   ",
            "line1\nline2",
            "safe \u{202E}evil",
            "safe \u{2066}evil",
            "\x1b[31mcmd",
            &"x".repeat(MAX_REVOKE_HINT_BYTES + 1),
        ] {
            let mut v = sample();
            v["plugins"][0]["revoke_hint"] = bad.into();
            assert!(parsed(&v).is_err(), "expected error for {bad:?}");
        }

        // Invalid size_bytes
        let mut bad_sz = sample();
        bad_sz["plugins"][0]["versions"][0]["artifacts"]["aarch64-apple-darwin"]["size_bytes"] =
            0.into();
        assert!(parsed(&bad_sz).is_err());

        // Overlong SemVer strings for version / min_hub are refused
        let long_ver = format!("1.0.0+{}", "a".repeat(MAX_VERSION_BYTES));
        let mut bad_ver = sample();
        bad_ver["plugins"][0]["latest"] = long_ver.clone().into();
        bad_ver["plugins"][0]["versions"][0]["version"] = long_ver.clone().into();
        assert!(parsed(&bad_ver).is_err());

        let mut bad_min_hub = sample();
        bad_min_hub["plugins"][0]["versions"][0]["min_hub"] = long_ver.into();
        assert!(parsed(&bad_min_hub).is_err());

        // Empty versions vector never panics in latest_version() / unsupported()
        let empty_plugin = Plugin {
            id: "empty".into(),
            kind: KIND_PROVIDER.into(),
            name: Text::One("Empty".into()),
            summary: Text::One("Empty".into()),
            platform: Some("example".into()),
            platform_name: None,
            identities: vec![Identity::Self_],
            capabilities: vec![],
            homepage: None,
            revoke_hint: None,
            latest: "0.1.0".into(),
            versions: vec![],
        };
        assert!(empty_plugin.latest_version().is_none());
        assert!(empty_plugin.unsupported(None).is_some());
    }

    #[test]
    fn companion_backup_data_defaults_false_and_parses_explicit_flag() {
        let with_companion = || {
            let mut v = sample();
            v["plugins"][0]["versions"][0]["companion"] = serde_json::json!({
                "id": "gateway",
                "entry": "bin/gateway",
                "scope": "shared",
                "health": {"kind": "unix_socket", "socket": "gw.sock"}
            });
            v
        };
        let base = with_companion();
        let idx = parsed(&base).unwrap();
        assert!(
            !idx.plugins[0].versions[0]
                .companion
                .as_ref()
                .unwrap()
                .backup_data,
            "omitted companion.backup_data must default to false (fail-closed)"
        );

        let mut explicit_false = with_companion();
        explicit_false["plugins"][0]["versions"][0]["companion"]["backup_data"] =
            serde_json::json!(false);
        let idx = parsed(&explicit_false).unwrap();
        assert!(
            !idx.plugins[0].versions[0]
                .companion
                .as_ref()
                .unwrap()
                .backup_data
        );

        let mut explicit_true = with_companion();
        explicit_true["plugins"][0]["versions"][0]["companion"]["backup_data"] =
            serde_json::json!(true);
        let idx = parsed(&explicit_true).unwrap();
        assert!(
            idx.plugins[0].versions[0]
                .companion
                .as_ref()
                .unwrap()
                .backup_data
        );
    }
}
