//! Reading a library's index and installing an archive from it: fetched over SSRF-hardened HTTP
//! (with origin/repo-scoped Bearer auth for private libraries and ETag conditional requests),
//! checked against the index's sha256 and optional byte size, and unpacked into a versioned
//! directory of its own.

use std::collections::HashMap;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use futures::StreamExt;
use sha2::{Digest, Sha256};

use super::index::{Address, Location, MAX_INDEX_BYTES};

/// The largest archive the Hub downloads.
pub const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum total unpacked file payload bytes accepted from one archive.
const MAX_UNPACKED_BYTES: u64 = 1024 * 1024 * 1024;
/// Maximum tar entries accepted from one archive.
const MAX_ENTRIES: usize = 10_000;
/// Upper bound on total decompressed tar stream bytes (payloads plus tar header/PAX overhead)
/// so a gzip bomb cannot spin indefinitely before hitting file-size limits.
const MAX_UNPACKED_STREAM_BYTES: u64 = MAX_UNPACKED_BYTES + (MAX_ENTRIES as u64) * 4096;
/// Maximum HTTP redirect hops followed when reading an index or downloading an archive.
const MAX_REDIRECTS: usize = 5;
/// Maximum stored ETag header length.
const MAX_ETAG_BYTES: usize = 200;
/// TCP/TLS connect timeout for plugin library HTTP requests.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Total timeout for reading a library's `steve-store.json` index (keeps sync fast and bounded).
const INDEX_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// Total timeout for downloading a plugin archive (up to 256 MiB).
const ARCHIVE_HTTP_TIMEOUT: Duration = Duration::from_secs(600);
/// Upper bound on cached per-host HTTP clients for owner-registered HTTPS libraries.
const MAX_HOST_CLIENTS: usize = 32;

/// Result of reading a library index (supports conditional `If-None-Match` / `304`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchedIndex {
    NotModified,
    Body {
        bytes: Vec<u8>,
        etag: Option<String>,
    },
}

/// Parameters for downloading, verifying, and unpacking one version of a plugin.
pub struct InstallArgs<'a> {
    pub address: &'a Address,
    pub at: &'a Location,
    pub sha256: &'a str,
    pub expected_size: Option<u64>,
    pub bearer: Option<&'a str>,
    pub plugin_dir: &'a Path,
    pub version: &'a str,
    pub entry: &'a str,
    /// Additional executables inside the same archive (e.g. a bundled companion daemon entry).
    pub extra_executables: &'a [&'a str],
    pub executable: bool,
    pub check: fn(&Path) -> Result<()>,
}

// ------------------------------------------------------------------ SSRF & auth scope policy

fn norm_host(h: &str) -> String {
    h.trim_end_matches('.').to_ascii_lowercase()
}

fn parse_host_ip(host: &str) -> Option<IpAddr> {
    let trimmed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    trimmed.parse::<IpAddr>().ok()
}

fn embedded_v4(hi: u16, lo: u16) -> Ipv4Addr {
    Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8)
}

/// IPv4 ranges that remote HTTPS plugin libraries may NEVER reach (loopback, cloud metadata /
/// link-local, unspecified, broadcast, multicast, reserved, IETF protocol, benchmarking).
fn is_always_forbidden_v4(v: Ipv4Addr) -> bool {
    let [a, b, c, _] = v.octets();
    v.is_loopback()                                 // 127/8
        || v.is_link_local()                        // 169.254/16 (cloud metadata 169.254.169.254)
        || v.is_unspecified()
        || a == 0                                   // 0/8
        || v.is_broadcast()
        || v.is_multicast()                         // 224/4
        || a >= 240                                 // 240/4 reserved
        || (a == 192 && b == 0 && c == 0)           // 192.0.0/24 IETF
        || (a == 198 && (b == 18 || b == 19)) // 198.18/15 benchmarking
}

/// Private intranet IPv4 ranges (RFC1918 and CGNAT/Tailscale), permitted ONLY for the exact
/// HTTPS host explicitly added by the instance owner—never for GitHub stores or cross-host targets.
fn is_private_intranet_v4(v: Ipv4Addr) -> bool {
    let [a, b, ..] = v.octets();
    v.is_private() || (a == 100 && (64..128).contains(&b))
}

fn is_aws_ipv6_metadata(v: Ipv6Addr) -> bool {
    v == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254)
}

fn is_always_forbidden_v6(v: Ipv6Addr) -> bool {
    if let Some(v4) = v.to_ipv4_mapped() {
        return is_always_forbidden_v4(v4);
    }
    let s = v.segments();
    v.is_loopback()
        || v.is_unspecified()
        || is_aws_ipv6_metadata(v)
        || (s[0] & 0xffc0) == 0xfe80                // fe80::/10 link-local
        || (s[0] & 0xffc0) == 0xfec0                // fec0::/10 site-local
        || (s[0] & 0xff00) == 0xff00                // ff00::/8 multicast
        || (s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0) // ::a.b.c.d compat
        || (s[0] == 0x64 && s[1] == 0xff9b && is_always_forbidden_v4(embedded_v4(s[6], s[7]))) // NAT64
        || (s[0] == 0x2002 && is_always_forbidden_v4(embedded_v4(s[1], s[2]))) // 6to4
        || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
}

fn is_private_intranet_v6(v: Ipv6Addr) -> bool {
    if let Some(v4) = v.to_ipv4_mapped() {
        return is_private_intranet_v4(v4);
    }
    let s = v.segments();
    ((s[0] & 0xfe00) == 0xfc00 && !is_aws_ipv6_metadata(v)) // fc00::/7 ULA (excluding AWS metadata)
        || (s[0] == 0x64 && s[1] == 0xff9b && is_private_intranet_v4(embedded_v4(s[6], s[7])))
        || (s[0] == 0x2002 && is_private_intranet_v4(embedded_v4(s[1], s[2])))
}

fn is_always_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => is_always_forbidden_v4(v),
        IpAddr::V6(v) => is_always_forbidden_v6(v),
    }
}

fn is_private_intranet_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => is_private_intranet_v4(v),
        IpAddr::V6(v) => is_private_intranet_v6(v),
    }
}

fn is_forbidden_hostname(host: &str) -> bool {
    let h = norm_host(host);
    h == "localhost"
        || h.ends_with(".localhost")
        || h == "metadata.google.internal"
        || h == "metadata.goog"
        || h == "instance-data"
}

/// Network boundary policy for fetching a plugin library's index and artifacts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NetPolicy {
    /// Strictly public routable HTTPS hosts only (used for GitHub stores and cross-host targets).
    PublicOnly,
    /// An owner-added HTTPS store host may resolve to RFC1918/Tailscale/ULA intranet addresses,
    /// while NEVER permitting loopback/metadata/link-local or plain HTTP, and requiring strictly
    /// public IPs for any other host (redirects or third-party artifact URLs).
    OwnerStoreHost(String),
    /// Local development/test library added explicitly as `http://127.0.0.1` or `http://[::1]`:
    /// may only contact loopback (`127.0.0.1` / `::1`) and never cloud metadata or external hosts.
    LoopbackDevOnly,
}

impl NetPolicy {
    pub(super) fn from_address(address: &Address) -> Self {
        match address {
            Address::GitHub { .. } | Address::Dir(_) => NetPolicy::PublicOnly,
            Address::Url(u) => match reqwest::Url::parse(u) {
                Ok(url) if super::index::loopback_http(&url) => NetPolicy::LoopbackDevOnly,
                Ok(url) => match url.host_str() {
                    Some(h) => NetPolicy::OwnerStoreHost(norm_host(h)),
                    None => NetPolicy::PublicOnly,
                },
                Err(_) => NetPolicy::PublicOnly,
            },
        }
    }

    fn check_ip(&self, host: &str, ip: IpAddr) -> Result<()> {
        match self {
            NetPolicy::LoopbackDevOnly => {
                if ip.is_loopback() {
                    Ok(())
                } else {
                    bail!("loopback library cannot reach non-loopback address {ip}")
                }
            }
            NetPolicy::PublicOnly => {
                if is_always_forbidden_ip(ip) || is_private_intranet_ip(ip) {
                    bail!("refusing internal or metadata address for {host} ({ip})")
                }
                Ok(())
            }
            NetPolicy::OwnerStoreHost(allowed) => {
                if is_always_forbidden_ip(ip) {
                    bail!("refusing loopback, link-local, or metadata address for {host} ({ip})")
                }
                if is_private_intranet_ip(ip) && norm_host(host) != *allowed {
                    bail!("refusing cross-host private address for {host} ({ip})")
                }
                Ok(())
            }
        }
    }

    /// Validates URL syntax, scheme, userinfo, hostname, and literal IP without hitting DNS or
    /// the test-only `STEVE_FORBID_REAL_HOSTS` switch.
    fn check_url_syntax(&self, url: &reqwest::Url) -> Result<()> {
        if !url.username().is_empty() || url.password().is_some() {
            bail!("URL must not embed credentials")
        }
        match self {
            NetPolicy::LoopbackDevOnly => {
                if !super::index::loopback_http(url) {
                    bail!("loopback library cannot leave http://127.0.0.1 or http://[::1]")
                }
                Ok(())
            }
            NetPolicy::PublicOnly | NetPolicy::OwnerStoreHost(_) => {
                if url.scheme() != "https" {
                    bail!("only https:// URLs are allowed")
                }
                let host = url.host_str().context("URL has no host")?;
                if is_forbidden_hostname(host) {
                    bail!("refusing forbidden host {host}")
                }
                if let Some(ip) = parse_host_ip(host) {
                    self.check_ip(host, ip)?;
                }
                Ok(())
            }
        }
    }

    fn check_fetch_url(&self, url: &reqwest::Url) -> Result<()> {
        self.check_url_syntax(url)?;
        steve_modules::net::check_url(url.as_str()).map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(())
    }
}

/// Syntax + IP-literal SSRF check when parsing a library address (`Address::parse`).
pub(super) fn check_store_address_url(url: &reqwest::Url) -> Result<()> {
    if super::index::loopback_http(url) {
        return Ok(());
    }
    let host = url.host_str().context("library address has no host")?;
    let policy = NetPolicy::OwnerStoreHost(norm_host(host));
    policy.check_url_syntax(url)
}

/// Syntax + IP-literal SSRF check when resolving an artifact URL against its parent library.
pub(super) fn check_artifact_url(store: &Address, url: &reqwest::Url) -> Result<()> {
    NetPolicy::from_address(store).check_url_syntax(url)
}

/// Origins/paths allowed to receive a private library's Vault Bearer token.
/// Computed from the registered library [`Address`], never from an untrusted `artifact.url`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AuthScope {
    None,
    SameOrigin {
        scheme: String,
        host: String,
        port: Option<u16>,
    },
    GitHubRepo {
        owner: String,
        repo: String,
    },
}

impl AuthScope {
    pub(super) fn from_address(address: &Address) -> Self {
        Self::from_address_with_loopback(address, cfg!(test))
    }

    pub(super) fn from_address_with_loopback(address: &Address, allow_loopback_http: bool) -> Self {
        match address {
            Address::Dir(_) => AuthScope::None,
            Address::GitHub { owner, repo } => AuthScope::GitHubRepo {
                owner: owner.clone(),
                repo: repo.clone(),
            },
            Address::Url(u) => match reqwest::Url::parse(u) {
                Ok(url) if super::index::bearer_scheme_allowed(&url, allow_loopback_http) => {
                    match url.host_str() {
                        Some(h) => AuthScope::SameOrigin {
                            scheme: url.scheme().to_owned(),
                            host: norm_host(h),
                            port: url.port_or_known_default(),
                        },
                        None => AuthScope::None,
                    }
                }
                Ok(_) | Err(_) => AuthScope::None,
            },
        }
    }

    pub(super) fn allows(&self, url: &reqwest::Url) -> bool {
        if !url.username().is_empty() || url.password().is_some() {
            return false;
        }
        match self {
            AuthScope::None => false,
            AuthScope::SameOrigin { scheme, host, port } => {
                #[cfg(not(test))]
                if url.scheme() != "https" {
                    return false;
                }
                url.scheme() == scheme
                    && url.host_str().is_some_and(|h| norm_host(h) == *host)
                    && url.port_or_known_default() == *port
            }
            AuthScope::GitHubRepo { owner, repo } => {
                if url.scheme() != "https" || url.port_or_known_default() != Some(443) {
                    return false;
                }
                let Some(host) = url.host_str().map(norm_host) else {
                    return false;
                };
                let lower_path = url.path().to_ascii_lowercase();
                if lower_path.contains("%2f")
                    || lower_path.contains("%5c")
                    || lower_path.contains("%00")
                {
                    return false;
                }
                let segments: Vec<&str> = url
                    .path_segments()
                    .map(Iterator::collect)
                    .unwrap_or_default();
                if segments
                    .iter()
                    .any(|seg| seg.is_empty() || *seg == "." || *seg == "..")
                {
                    return false;
                }
                if host == "raw.githubusercontent.com" {
                    segments.len() >= 3
                        && segments[0].eq_ignore_ascii_case(owner)
                        && segments[1].eq_ignore_ascii_case(repo)
                } else if host == "api.github.com" {
                    segments.len() >= 4
                        && segments[0].eq_ignore_ascii_case("repos")
                        && segments[1].eq_ignore_ascii_case(owner)
                        && segments[2].eq_ignore_ascii_case(repo)
                } else {
                    false
                }
            }
        }
    }
}

/// DNS lookup abstraction (replaceable in unit tests for deterministic DNS-rebinding checks).
#[async_trait]
trait DnsLookup: Send + Sync {
    async fn lookup(&self, host: &str) -> std::io::Result<Vec<IpAddr>>;
}

struct SystemDnsLookup;

#[async_trait]
impl DnsLookup for SystemDnsLookup {
    async fn lookup(&self, host: &str) -> std::io::Result<Vec<IpAddr>> {
        Ok(tokio::net::lookup_host((host, 0))
            .await?
            .map(|a| a.ip())
            .collect())
    }
}

/// Custom `reqwest` DNS resolver enforcing [`NetPolicy`] at connection time to stop DNS rebinding.
struct StoreDnsGuard {
    policy: NetPolicy,
    lookup: Arc<dyn DnsLookup>,
}

impl StoreDnsGuard {
    fn new(policy: NetPolicy) -> Self {
        Self {
            policy,
            lookup: Arc::new(SystemDnsLookup),
        }
    }

    #[cfg(test)]
    fn with_lookup(policy: NetPolicy, lookup: Arc<dyn DnsLookup>) -> Self {
        Self { policy, lookup }
    }

    async fn resolve_host(&self, host: &str) -> Result<Vec<SocketAddr>, String> {
        if !matches!(self.policy, NetPolicy::LoopbackDevOnly) && is_forbidden_hostname(host) {
            return Err(format!("refusing forbidden host {host}"));
        }
        let ips = self
            .lookup
            .lookup(host)
            .await
            .map_err(|e| format!("DNS lookup failed for {host}: {e}"))?;
        if ips.is_empty() {
            return Err(format!("no addresses resolved for {host}"));
        }
        for ip in &ips {
            if let Err(e) = self.policy.check_ip(host, *ip) {
                return Err(e.to_string());
            }
        }
        Ok(ips.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect())
    }
}

impl reqwest::dns::Resolve for StoreDnsGuard {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let policy = self.policy.clone();
        let lookup = self.lookup.clone();
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let guard = StoreDnsGuard { policy, lookup };
            let addrs = guard
                .resolve_host(&host)
                .await
                .map_err(|msg| -> Box<dyn std::error::Error + Send + Sync> { msg.into() })?;
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

fn build_client(policy: NetPolicy) -> reqwest::Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent("Steve-plugins/2")
        // Redirects are followed manually in `get_with_auth` so each hop is SSRF-checked and
        // Bearer credentials are strictly scoped and permanently stripped after leaving scope.
        // Note: if `HTTPS_PROXY` is set in the Hub environment, `StoreDnsGuard` resolves and
        // enforces `policy` on the proxy host itself (while target-host resolution happens on the
        // proxy); loopback dev stores disable proxies via `.no_proxy()`.
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(StoreDnsGuard::new(policy.clone())))
        .connect_timeout(CONNECT_TIMEOUT);
    if matches!(policy, NetPolicy::LoopbackDevOnly) {
        builder = builder.no_proxy();
    }
    builder.build()
}

/// Pool of SSRF-hardened HTTP clients keyed by network policy (avoiding reloading OS TLS roots on
/// every sync while isolating GitHub/public stores, loopback dev stores, and owner HTTPS stores).
pub struct HttpPool {
    public: reqwest::Client,
    loopback: reqwest::Client,
    store_hosts: Mutex<HashMap<String, reqwest::Client>>,
}

impl HttpPool {
    pub fn new() -> reqwest::Result<Self> {
        Ok(Self {
            public: build_client(NetPolicy::PublicOnly)?,
            loopback: build_client(NetPolicy::LoopbackDevOnly)?,
            store_hosts: Mutex::new(HashMap::new()),
        })
    }

    fn client_for(&self, policy: &NetPolicy) -> Result<reqwest::Client> {
        match policy {
            NetPolicy::PublicOnly => Ok(self.public.clone()),
            NetPolicy::LoopbackDevOnly => Ok(self.loopback.clone()),
            NetPolicy::OwnerStoreHost(host) => {
                let mut map = self.store_hosts.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(existing) = map.get(host) {
                    return Ok(existing.clone());
                }
                let built = build_client(NetPolicy::OwnerStoreHost(host.clone()))
                    .context("building library HTTP client")?;
                if map.len() >= MAX_HOST_CLIENTS {
                    map.clear();
                }
                map.insert(host.clone(), built.clone());
                Ok(built)
            }
        }
    }
}

fn is_redirect_status(status: reqwest::StatusCode) -> bool {
    matches!(
        status,
        reqwest::StatusCode::MOVED_PERMANENTLY
            | reqwest::StatusCode::FOUND
            | reqwest::StatusCode::SEE_OTHER
            | reqwest::StatusCode::TEMPORARY_REDIRECT
            | reqwest::StatusCode::PERMANENT_REDIRECT
    )
}

fn format_send_error(err: &reqwest::Error, url: &reqwest::Url) -> anyhow::Error {
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    while let Some(s) = source {
        let msg = s.to_string();
        if msg.contains("refusing ") || msg.contains("loopback library cannot") {
            return anyhow::anyhow!("{msg}");
        }
        source = s.source();
    }
    if err.is_timeout() {
        return anyhow::anyhow!("{} timed out", host(url.as_str()));
    }
    anyhow::anyhow!("{} not reachable", host(url.as_str()))
}

async fn get_with_auth(
    http: &HttpPool,
    policy: &NetPolicy,
    auth_scope: &AuthScope,
    url: &str,
    bearer: Option<&str>,
    if_none_match: Option<&str>,
    binary: bool,
    timeout: Duration,
) -> Result<reqwest::Response> {
    let client = http.client_for(policy)?;
    let mut current = reqwest::Url::parse(url).context("invalid download URL")?;
    // Monotonic latch: once any hop leaves the library's trusted AuthScope, Bearer auth stays
    // permanently disabled for the remainder of the redirect chain (stopping bounce-back leaks).
    let mut auth_allowed = bearer.is_some() && auth_scope.allows(&current);
    for hop in 0..=MAX_REDIRECTS {
        policy.check_fetch_url(&current)?;
        if !auth_scope.allows(&current) {
            auth_allowed = false;
        }
        let mut req = client.get(current.clone()).timeout(timeout);
        if auth_allowed && let Some(token) = bearer {
            req = req.bearer_auth(token);
        }
        if hop == 0
            && let Some(etag) = if_none_match
        {
            req = req.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        if binary
            && current
                .host_str()
                .is_some_and(|h| h.eq_ignore_ascii_case("api.github.com"))
        {
            req = req.header(reqwest::header::ACCEPT, "application/octet-stream");
        }
        let r = req
            .send()
            .await
            .map_err(|e| format_send_error(&e, &current))?;
        if r.status() == reqwest::StatusCode::NOT_MODIFIED && if_none_match.is_some() {
            return Ok(r);
        }
        if is_redirect_status(r.status()) {
            if hop == MAX_REDIRECTS {
                bail!("too many redirects from {}", host(current.as_str()))
            }
            let loc = r
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .context("redirect without Location header")?;
            current = current.join(loc).context("invalid redirect target")?;
            continue;
        }
        if r.status().is_success() {
            return Ok(r);
        }
        bail!(
            "{} answered {}",
            host(current.as_str()),
            r.status().as_u16()
        )
    }
    bail!("too many redirects from {}", host(url))
}

fn host(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| "the server".into())
}

/// Reads the index file's bytes, supporting conditional ETag checks and scoped Bearer auth for
/// private HTTPS/GitHub plugin libraries.
pub async fn read_index(
    http: &HttpPool,
    address: &Address,
    bearer: Option<&str>,
    etag: Option<&str>,
) -> Result<FetchedIndex> {
    match address.index_location() {
        Location::File(p) => {
            let meta = std::fs::metadata(&p)
                .with_context(|| format!("no {} there", super::index::INDEX_FILE))?;
            if meta.len() > MAX_INDEX_BYTES as u64 {
                bail!("the index is larger than 1 MiB")
            }
            Ok(FetchedIndex::Body {
                bytes: std::fs::read(&p)?,
                etag: None,
            })
        }
        Location::Url(url) => {
            let policy = NetPolicy::from_address(address);
            let scope = AuthScope::from_address(address);
            let resp = get_with_auth(
                http,
                &policy,
                &scope,
                &url,
                bearer,
                etag,
                false,
                INDEX_HTTP_TIMEOUT,
            )
            .await?;
            if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
                return Ok(FetchedIndex::NotModified);
            }
            let next_etag = resp
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= MAX_ETAG_BYTES)
                .map(str::to_owned);
            let mut body = resp.bytes_stream();
            let mut out = Vec::new();
            while let Some(chunk) = body.next().await {
                out.extend_from_slice(&chunk.context("the index was cut short")?);
                if out.len() > MAX_INDEX_BYTES {
                    bail!("the index is larger than 1 MiB")
                }
            }
            Ok(FetchedIndex::Body {
                bytes: out,
                etag: next_etag,
            })
        }
    }
}

/// Fetches the archive to `to` and returns `(sha256_hex, byte_size)`, aborting mid-stream if the
/// payload exceeds `expected_size` or [`MAX_ARCHIVE_BYTES`].
async fn fetch(
    http: &HttpPool,
    address: &Address,
    at: &Location,
    bearer: Option<&str>,
    expected_size: Option<u64>,
    to: &Path,
) -> Result<(String, u64)> {
    use tokio::io::AsyncWriteExt;
    let limit = expected_size
        .map(|e| e.min(MAX_ARCHIVE_BYTES))
        .unwrap_or(MAX_ARCHIVE_BYTES);
    let check_limit = |size: u64| -> Result<()> {
        if size > limit {
            if let Some(expected) = expected_size
                && expected < MAX_ARCHIVE_BYTES
            {
                bail!("the archive exceeds the index size ({expected} bytes)");
            }
            bail!("the archive is larger than 256 MiB");
        }
        Ok(())
    };
    let mut hash = Sha256::new();
    let mut size = 0u64;
    let mut file = tokio::fs::File::create(to).await?;
    match at {
        Location::File(p) => {
            let mut src = tokio::fs::File::open(p)
                .await
                .with_context(|| format!("no archive at {}", p.display()))?;
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = tokio::io::AsyncReadExt::read(&mut src, &mut buf).await?;
                if n == 0 {
                    break;
                }
                size = size
                    .checked_add(n as u64)
                    .ok_or_else(|| anyhow::anyhow!("the archive is larger than 256 MiB"))?;
                check_limit(size)?;
                hash.update(&buf[..n]);
                file.write_all(&buf[..n]).await?;
            }
        }
        Location::Url(url) => {
            let policy = NetPolicy::from_address(address);
            let scope = AuthScope::from_address(address);
            let mut body = get_with_auth(
                http,
                &policy,
                &scope,
                url,
                bearer,
                None,
                true,
                ARCHIVE_HTTP_TIMEOUT,
            )
            .await?
            .bytes_stream();
            while let Some(chunk) = body.next().await {
                let chunk = chunk.context("the download was cut short")?;
                size = size
                    .checked_add(chunk.len() as u64)
                    .ok_or_else(|| anyhow::anyhow!("the archive is larger than 256 MiB"))?;
                check_limit(size)?;
                hash.update(&chunk);
                file.write_all(&chunk).await?;
            }
        }
    }
    file.flush().await?;
    Ok((hex::encode(hash.finalize()), size))
}

/// Hard-capped reader that errors immediately when decompressed bytes exceed `limit`.
struct LimitedReader<R> {
    inner: R,
    remaining: u64,
}

impl<R: Read> Read for LimitedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let max_read = (buf.len() as u64).min(self.remaining.saturating_add(1)) as usize;
        let n = self.inner.read(&mut buf[..max_read])?;
        if (n as u64) > self.remaining {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the archive unpacks past the decompressed size limit",
            ));
        }
        self.remaining -= n as u64;
        Ok(n)
    }
}

/// Unpacks a `.tar.gz` into `dest` (which exists and is empty). Only directories and regular files
/// with paths inside `dest` are accepted: an archive with a link, a device or a path that leaves
/// is refused whole. A file is executable when the archive says so; nothing else of its mode,
/// owner or times is kept.
fn unpack(archive: &Path, dest: &Path) -> Result<()> {
    unpack_with_limits(archive, dest, MAX_UNPACKED_BYTES, MAX_UNPACKED_STREAM_BYTES)
}

fn unpack_with_limits(
    archive: &Path,
    dest: &Path,
    max_unpacked_bytes: u64,
    max_stream_bytes: u64,
) -> Result<()> {
    let file = std::fs::File::open(archive)?;
    let limited = LimitedReader {
        inner: flate2::read::GzDecoder::new(file),
        remaining: max_stream_bytes,
    };
    let mut tar = tar::Archive::new(limited);
    let mut total = 0u64;
    for (n, entry) in tar.entries().context("not a .tar.gz archive")?.enumerate() {
        if n >= MAX_ENTRIES {
            bail!("the archive has more than {MAX_ENTRIES} entries")
        }
        let mut entry = entry.context("not a .tar.gz archive")?;
        let path = entry.path()?.into_owned();
        let mut rel = PathBuf::new();
        for c in path.components() {
            match c {
                Component::Normal(p) => rel.push(p),
                Component::CurDir => {}
                _ => bail!("the archive has a path that leaves it: {}", path.display()),
            }
        }
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            std::fs::create_dir_all(dest.join(&rel))?;
            continue;
        }
        if !kind.is_file() {
            bail!(
                "the archive has something other than files and directories: {}",
                path.display()
            )
        }
        if rel.as_os_str().is_empty() {
            continue;
        }
        // Use PAX-aware `entry.size()` (handles >8 GiB PAX extended headers) and checked arithmetic.
        let size = entry.size();
        total = total
            .checked_add(size)
            .ok_or_else(|| anyhow::anyhow!("the archive unpacks to more than 1 GiB"))?;
        if total > max_unpacked_bytes {
            bail!("the archive unpacks to more than 1 GiB")
        }
        let to = dest.join(&rel);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let executable = entry.header().mode().unwrap_or(0) & 0o111 != 0;
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&to)
            .with_context(|| format!("the archive has {} twice", path.display()))?;
        let copied = std::io::copy(&mut (&mut entry).take(size), &mut out)?;
        if copied != size {
            bail!("the archive entry {} was truncated", path.display())
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o644 };
            out.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = executable;
    }
    Ok(())
}

/// Validated, SHA-256-verified, unpacked plugin archive waiting on disk to be atomically committed
/// into `<plugin_dir>/<version>`. Automatically cleans up its staging tree if dropped before or
/// after committing.
pub struct StagedInstall {
    tmp: PathBuf,
    root: PathBuf,
}

impl Drop for StagedInstall {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.tmp);
    }
}

/// Downloads, verifies (`expected_size` and `sha256`), unpacks, and validates entry executables of
/// a plugin archive under `staging_parent` without mutating any installed version directory yet.
pub async fn stage_archive(
    http: &HttpPool,
    args: &InstallArgs<'_>,
    staging_parent: &Path,
) -> Result<StagedInstall> {
    for rel in std::iter::once(args.entry).chain(args.extra_executables.iter().copied()) {
        if !super::index::entry_ok(rel) {
            bail!("invalid archive entry path {rel:?}")
        }
    }
    let tmp = staging_parent.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp)?;
    let root = tmp.join("root");
    let staged = StagedInstall {
        tmp: tmp.clone(),
        root: root.clone(),
    };
    let archive = tmp.join("archive.tar.gz");
    let (got, size) = fetch(
        http,
        args.address,
        args.at,
        args.bearer,
        args.expected_size,
        &archive,
    )
    .await?;
    if let Some(expected) = args.expected_size
        && size != expected
    {
        bail!("the archive size ({size}) does not match the index ({expected})")
    }
    if !got.eq_ignore_ascii_case(args.sha256) {
        bail!("the archive is not the one the index names (sha256 {got})")
    }
    std::fs::create_dir_all(&root)?;
    let (a, r) = (archive, root.clone());
    tokio::task::spawn_blocking(move || unpack(&a, &r)).await??;
    for (rel, is_primary) in std::iter::once((args.entry, true))
        .chain(args.extra_executables.iter().map(|e| (*e, false)))
    {
        let file_path = root.join(rel);
        let meta = std::fs::symlink_metadata(&file_path)
            .with_context(|| format!("the archive has no {rel}"))?;
        if !meta.is_file() {
            bail!("{rel} in the archive is not a file")
        }
        if is_primary {
            (args.check)(&file_path)?;
        }
        #[cfg(unix)]
        if args.executable || !is_primary {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    Ok(staged)
}

/// Atomically swaps a staged archive from [`stage_archive`] into `<plugin_dir>/<version>`,
/// restoring any prior directory at that version path if the final rename fails.
pub fn commit_staged(staged: StagedInstall, plugin_dir: &Path, version: &str) -> Result<PathBuf> {
    std::fs::create_dir_all(plugin_dir)?;
    let dest = plugin_dir.join(version);
    let backup = staged.tmp.join("prev-dest");
    let backed_up = match std::fs::rename(&dest, &backup) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    if let Err(e) = std::fs::rename(&staged.root, &dest) {
        if backed_up {
            let _ = std::fs::rename(&backup, &dest);
        }
        return Err(e.into());
    }
    Ok(dest)
}

/// Installs the archive as `<plugin_dir>/<version>`: downloaded beside it, checked against
/// `sha256` and optional `expected_size`, unpacked, and swapped into place without deleting any
/// existing directory before the rename succeeds.
pub async fn install(http: &HttpPool, args: InstallArgs<'_>) -> Result<PathBuf> {
    let staged = stage_archive(http, &args, args.plugin_dir).await?;
    commit_staged(staged, args.plugin_dir, args.version)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::Router;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::get;

    /// A `.tar.gz` of `(path, mode, bytes)` files; returns its sha256.
    pub(crate) fn archive(to: &Path, files: &[(&str, u32, &[u8])]) -> String {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        for (path, mode, bytes) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(bytes.len() as u64);
            h.set_mode(*mode);
            h.set_cksum();
            tar.append_data(&mut h, path, *bytes).unwrap();
        }
        let bytes = tar.into_inner().unwrap().finish().unwrap();
        std::fs::write(to, &bytes).unwrap();
        hex::encode(Sha256::digest(&bytes))
    }

    async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://127.0.0.1:{}", addr.port()), handle)
    }

    #[test]
    fn auth_scope_restricts_bearer_to_store_origin_or_github_repo() {
        let gh = Address::GitHub {
            owner: "Org".into(),
            repo: "Priv".into(),
        };
        let gh_scope = AuthScope::from_address(&gh);
        for ok in [
            "https://raw.githubusercontent.com/org/priv/HEAD/steve-store.json",
            "https://api.github.com/repos/Org/Priv/releases/assets/42",
        ] {
            assert!(
                gh_scope.allows(&reqwest::Url::parse(ok).unwrap()),
                "should allow {ok}"
            );
        }
        for bad in [
            "https://raw.githubusercontent.com/org/priv-other/HEAD/steve-store.json",
            "https://api.github.com/repos/other/priv/releases/assets/42",
            "https://api.github.com/repos/org/priv",
            "https://api.github.com//repos/org/priv/releases/assets/42",
            "https://api.github.com/repos//org/priv/releases/assets/42",
            "https://raw.githubusercontent.com//org/priv/HEAD/steve-store.json",
            "https://raw.githubusercontent.com/org/priv%2f..%2fother/HEAD/steve-store.json",
            "https://api.github.com/repos/org/priv/contents/a%5cb",
            "https://api.github.com/repos/org/priv/contents/a%00b",
            "https://objects.githubusercontent.com/pre-signed/archive.tar.gz",
            "https://evil.example/archive.tar.gz",
            "http://api.github.com/repos/org/priv/releases/assets/42",
            "https://api.github.com:8443/repos/org/priv/releases/assets/42",
            "https://user:pw@api.github.com/repos/org/priv/releases/assets/42",
        ] {
            assert!(
                !gh_scope.allows(&reqwest::Url::parse(bad).unwrap()),
                "must refuse {bad}"
            );
        }

        let loopback = Address::Url("http://127.0.0.1:9000/steve-store.json".into());
        assert_eq!(
            AuthScope::from_address_with_loopback(&loopback, false),
            AuthScope::None,
            "production auth scope must never send Bearer tokens over plaintext http://127.0.0.1"
        );
        assert!(
            AuthScope::from_address_with_loopback(&loopback, true)
                .allows(&reqwest::Url::parse("http://127.0.0.1:9000/a.tar.gz").unwrap())
        );

        let custom = Address::Url("https://plugins.example:8443/v2/steve-store.json".into());
        let custom_scope = AuthScope::from_address(&custom);
        assert!(
            custom_scope.allows(
                &reqwest::Url::parse("https://plugins.example:8443/files/a.tar.gz").unwrap()
            )
        );
        assert!(
            !custom_scope
                .allows(&reqwest::Url::parse("https://plugins.example/files/a.tar.gz").unwrap())
        );
        assert!(
            !custom_scope
                .allows(&reqwest::Url::parse("https://cdn.example/files/a.tar.gz").unwrap())
        );
        assert!(
            !AuthScope::from_address(&Address::Dir("/srv/plugins".into()))
                .allows(&reqwest::Url::parse("https://plugins.example/a.tar.gz").unwrap())
        );
    }

    struct FakeDns(HashMap<String, Vec<IpAddr>>);

    #[async_trait]
    impl DnsLookup for FakeDns {
        async fn lookup(&self, host: &str) -> std::io::Result<Vec<IpAddr>> {
            self.0
                .get(&norm_host(host))
                .cloned()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "unknown host"))
        }
    }

    #[tokio::test]
    async fn ssrf_policy_and_dns_guard_block_downgrade_loopback_metadata_and_rebinding() {
        let gh_policy = NetPolicy::from_address(&Address::GitHub {
            owner: "o".into(),
            repo: "r".into(),
        });
        for bad in [
            "http://127.0.0.1:8080/steve-store.json",
            "http://[::1]:8080/steve-store.json",
            "http://example.com/archive.tar.gz",
            "https://127.0.0.1/archive.tar.gz",
            "https://0x7f000001/archive.tar.gz",
            "https://localhost/archive.tar.gz",
            "https://sub.localhost/archive.tar.gz",
            "https://[::1]/archive.tar.gz",
            "https://169.254.169.254/latest/meta-data",
            "https://[::ffff:169.254.169.254]/latest/meta-data",
            "https://[::ffff:127.0.0.1]/secret",
            "https://[fd00:ec2::254]/latest/meta-data",
            "https://[fe80::1]/secret",
            "https://metadata.google.internal/computeMetadata/v1/",
            "https://10.0.0.1/internal.tar.gz",
            "https://192.168.1.5/internal.tar.gz",
            "https://100.64.0.1/tailnet.tar.gz",
            "https://user:pass@example.com/archive.tar.gz",
        ] {
            assert!(
                gh_policy
                    .check_url_syntax(&reqwest::Url::parse(bad).unwrap())
                    .is_err(),
                "GitHub policy must block {bad}"
            );
        }

        // DNS rebinding checks via FakeDns
        let fake = Arc::new(FakeDns(HashMap::from([
            (
                "rebind-loopback.example".into(),
                vec!["127.0.0.1".parse().unwrap()],
            ),
            (
                "rebind-meta.example".into(),
                vec!["169.254.169.254".parse().unwrap()],
            ),
            (
                "rebind-v6meta.example".into(),
                vec!["fd00:ec2::254".parse().unwrap()],
            ),
            (
                "rebind-nat64.example".into(),
                vec!["64:ff9b::a9fe:a9fe".parse().unwrap()],
            ),
            (
                "rebind-private.example".into(),
                vec!["10.1.2.3".parse().unwrap()],
            ),
            (
                "public.example".into(),
                vec!["93.184.216.34".parse().unwrap()],
            ),
            ("intranet.lan".into(), vec!["10.1.2.3".parse().unwrap()]),
            ("other.lan".into(), vec!["10.1.2.4".parse().unwrap()]),
        ])));
        let pub_guard = StoreDnsGuard::with_lookup(NetPolicy::PublicOnly, fake.clone());
        for bad in [
            "rebind-loopback.example",
            "rebind-meta.example",
            "rebind-v6meta.example",
            "rebind-nat64.example",
            "rebind-private.example",
            "localhost",
        ] {
            assert!(
                pub_guard.resolve_host(bad).await.is_err(),
                "must block {bad}"
            );
        }
        assert!(pub_guard.resolve_host("public.example").await.is_ok());

        // Owner-configured HTTPS store host may reach its own RFC1918 IP, never metadata/loopback/other private host
        let owner_guard = StoreDnsGuard::with_lookup(
            NetPolicy::OwnerStoreHost("intranet.lan".into()),
            fake.clone(),
        );
        assert!(owner_guard.resolve_host("intranet.lan").await.is_ok());
        assert!(owner_guard.resolve_host("other.lan").await.is_err());
        assert!(
            owner_guard
                .resolve_host("rebind-meta.example")
                .await
                .is_err()
        );
        assert!(
            owner_guard
                .resolve_host("rebind-loopback.example")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn http_304_not_modified_and_etag_work_without_redirect_error() {
        let app = Router::new().route(
            "/steve-store.json",
            get(|headers: HeaderMap| async move {
                if headers
                    .get(reqwest::header::IF_NONE_MATCH)
                    .and_then(|v| v.to_str().ok())
                    == Some("\"v2-etag\"")
                {
                    return (StatusCode::NOT_MODIFIED, HeaderMap::new(), Vec::new());
                }
                let mut out = HeaderMap::new();
                out.insert(reqwest::header::ETAG, "\"v2-etag\"".parse().unwrap());
                (StatusCode::OK, out, b"{\"store\":2}".to_vec())
            }),
        );
        let (base, server) = serve(app).await;
        let http = HttpPool::new().unwrap();
        let addr = Address::Url(format!("{base}/steve-store.json"));

        let first = read_index(&http, &addr, None, None).await.unwrap();
        let etag = match first {
            FetchedIndex::Body { bytes, etag } => {
                assert_eq!(bytes, b"{\"store\":2}");
                etag.expect("ETag returned")
            }
            FetchedIndex::NotModified => panic!("expected body on first read"),
        };
        assert_eq!(etag, "\"v2-etag\"");

        let second = read_index(&http, &addr, None, Some(&etag)).await.unwrap();
        assert_eq!(second, FetchedIndex::NotModified);
        server.abort();
    }

    #[tokio::test]
    async fn redirects_keep_auth_same_origin_strip_cross_origin_and_never_reattach_on_bounce_back()
    {
        #[derive(Clone, Default)]
        struct Seen(Arc<Mutex<Vec<(String, Option<String>)>>>);

        let seen = Seen::default();

        // Server B: different origin (different loopback port)
        let seen_b = seen.clone();
        let bounce_target = Arc::new(Mutex::new(String::new()));
        let bounce_for_b = bounce_target.clone();
        let app_b = Router::new()
            .route(
                "/hop",
                get(move |headers: HeaderMap| {
                    let seen_b = seen_b.clone();
                    let bounce_for_b = bounce_for_b.clone();
                    async move {
                        let auth = headers
                            .get(reqwest::header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        seen_b.0.lock().unwrap().push(("B/hop".into(), auth));
                        let target = bounce_for_b.lock().unwrap().clone();
                        (StatusCode::FOUND, [(reqwest::header::LOCATION, target)]).into_response()
                    }
                }),
            )
            .route(
                "/third-party.tar.gz",
                get({
                    let seen_b = seen.clone();
                    move |headers: HeaderMap| {
                        let seen_b = seen_b.clone();
                        async move {
                            let auth = headers
                                .get(reqwest::header::AUTHORIZATION)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_owned);
                            seen_b
                                .0
                                .lock()
                                .unwrap()
                                .push(("B/third-party".into(), auth));
                            (StatusCode::OK, b"payload".to_vec())
                        }
                    }
                }),
            );
        let (base_b, srv_b) = serve(app_b).await;

        // Server A: the library's own origin
        let base_b_for_a = base_b.clone();
        let app_a = Router::new()
            .route(
                "/same",
                get(|State(seen): State<Seen>, headers: HeaderMap| async move {
                    let auth = headers
                        .get(reqwest::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    seen.0.lock().unwrap().push(("A/same".into(), auth));
                    (StatusCode::FOUND, [(reqwest::header::LOCATION, "/final")]).into_response()
                }),
            )
            .route(
                "/bounce",
                get(move |State(seen): State<Seen>, headers: HeaderMap| {
                    let target = format!("{base_b_for_a}/hop");
                    async move {
                        let auth = headers
                            .get(reqwest::header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        seen.0.lock().unwrap().push(("A/bounce".into(), auth));
                        (StatusCode::FOUND, [(reqwest::header::LOCATION, target)]).into_response()
                    }
                }),
            )
            .route(
                "/to-metadata",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [(
                            reqwest::header::LOCATION,
                            "http://169.254.169.254/latest/meta-data",
                        )],
                    )
                }),
            )
            .route(
                "/final",
                get(|State(seen): State<Seen>, headers: HeaderMap| async move {
                    let auth = headers
                        .get(reqwest::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    seen.0.lock().unwrap().push(("A/final".into(), auth));
                    (StatusCode::OK, b"ok".to_vec())
                }),
            )
            .with_state(seen.clone());
        let (base_a, srv_a) = serve(app_a).await;
        *bounce_target.lock().unwrap() = format!("{base_a}/final");

        let http = HttpPool::new().unwrap();
        let store_addr = Address::Url(format!("{base_a}/steve-store.json"));
        let policy = NetPolicy::from_address(&store_addr);
        let scope = AuthScope::from_address(&store_addr);

        // 1) Same-origin redirect keeps Bearer on both hops
        get_with_auth(
            &http,
            &policy,
            &scope,
            &format!("{base_a}/same"),
            Some("pat-secret"),
            None,
            false,
            INDEX_HTTP_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(
            *seen.0.lock().unwrap(),
            vec![
                ("A/same".into(), Some("Bearer pat-secret".into())),
                ("A/final".into(), Some("Bearer pat-secret".into())),
            ]
        );
        seen.0.lock().unwrap().clear();

        // 2) Cross-origin redirect strips Bearer AND bouncing back to A NEVER re-attaches it
        get_with_auth(
            &http,
            &policy,
            &scope,
            &format!("{base_a}/bounce"),
            Some("pat-secret"),
            None,
            false,
            INDEX_HTTP_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(
            *seen.0.lock().unwrap(),
            vec![
                ("A/bounce".into(), Some("Bearer pat-secret".into())),
                ("B/hop".into(), None),
                ("A/final".into(), None),
            ]
        );
        seen.0.lock().unwrap().clear();

        // 3) Third-party artifact URL on hop 0 NEVER receives the store's Bearer token
        get_with_auth(
            &http,
            &policy,
            &scope,
            &format!("{base_b}/third-party.tar.gz"),
            Some("pat-secret"),
            None,
            true,
            ARCHIVE_HTTP_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(
            *seen.0.lock().unwrap(),
            vec![("B/third-party".into(), None)]
        );

        // 4) Redirect to cloud metadata is refused
        let err = get_with_auth(
            &http,
            &policy,
            &scope,
            &format!("{base_a}/to-metadata"),
            Some("pat-secret"),
            None,
            false,
            INDEX_HTTP_TIMEOUT,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("loopback"), "{err}");

        srv_a.abort();
        srv_b.abort();
    }

    #[tokio::test]
    async fn fetch_aborts_early_when_stream_exceeds_declared_expected_size() {
        let app = Router::new().route(
            "/big.tar.gz",
            get(|| async { (StatusCode::OK, vec![b'A'; 512 * 1024]) }),
        );
        let (base, srv) = serve(app).await;
        let http = HttpPool::new().unwrap();
        let addr = Address::Url(format!("{base}/steve-store.json"));
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out.tar.gz");
        let err = fetch(
            &http,
            &addr,
            &Location::Url(format!("{base}/big.tar.gz")),
            None,
            Some(128),
            &dest,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("exceeds the index size"), "{err}");
        srv.abort();
    }

    #[tokio::test]
    async fn an_archive_is_installed_only_when_it_is_the_one_named() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("p.tar.gz");
        let sha = archive(
            &src,
            &[
                ("bin/run", 0o755, b"#!/bin/sh\n"),
                ("bin/companion", 0o644, b"#!/bin/sh\n"),
                ("README", 0o644, b"hi"),
            ],
        );
        let actual_size = std::fs::metadata(&src).unwrap().len();
        let plugin_dir = dir.path().join("installed/p");
        let http = HttpPool::new().unwrap();
        let store_addr = Address::Dir(dir.path().to_path_buf());
        let at = Location::File(src);

        let ok = |_: &Path| Ok(());
        // Defense-in-depth: invalid entry paths are refused even if caller skipped index validation
        let bad_entry = install(
            &http,
            InstallArgs {
                address: &store_addr,
                at: &at,
                sha256: &sha,
                expected_size: Some(actual_size),
                bearer: None,
                plugin_dir: &plugin_dir,
                version: "1.0.0",
                entry: "../escape",
                extra_executables: &[],
                executable: true,
                check: ok,
            },
        )
        .await;
        assert!(
            bad_entry
                .unwrap_err()
                .to_string()
                .contains("invalid archive entry")
        );

        let wrong = install(
            &http,
            InstallArgs {
                address: &store_addr,
                at: &at,
                sha256: &"0".repeat(64),
                expected_size: None,
                bearer: None,
                plugin_dir: &plugin_dir,
                version: "1.0.0",
                entry: "bin/run",
                extra_executables: &[],
                executable: true,
                check: ok,
            },
        )
        .await;
        assert!(
            wrong
                .unwrap_err()
                .to_string()
                .contains("not the one the index names")
        );

        let wrong_size = install(
            &http,
            InstallArgs {
                address: &store_addr,
                at: &at,
                sha256: &sha,
                expected_size: Some(actual_size + 1),
                bearer: None,
                plugin_dir: &plugin_dir,
                version: "1.0.0",
                entry: "bin/run",
                extra_executables: &[],
                executable: true,
                check: ok,
            },
        )
        .await;
        assert!(wrong_size.unwrap_err().to_string().contains("archive size"));

        let missing = install(
            &http,
            InstallArgs {
                address: &store_addr,
                at: &at,
                sha256: &sha,
                expected_size: Some(actual_size),
                bearer: None,
                plugin_dir: &plugin_dir,
                version: "1.0.0",
                entry: "bin/other",
                extra_executables: &[],
                executable: true,
                check: ok,
            },
        )
        .await;
        assert!(missing.unwrap_err().to_string().contains("no bin/other"));

        let missing_companion = install(
            &http,
            InstallArgs {
                address: &store_addr,
                at: &at,
                sha256: &sha,
                expected_size: Some(actual_size),
                bearer: None,
                plugin_dir: &plugin_dir,
                version: "1.0.0",
                entry: "bin/run",
                extra_executables: &["bin/missing-daemon"],
                executable: true,
                check: ok,
            },
        )
        .await;
        assert!(
            missing_companion
                .unwrap_err()
                .to_string()
                .contains("no bin/missing-daemon")
        );
        // nothing is left behind by refused installs
        assert_eq!(std::fs::read_dir(&plugin_dir).unwrap().count(), 0);

        let dest = install(
            &http,
            InstallArgs {
                address: &store_addr,
                at: &at,
                sha256: &sha,
                expected_size: Some(actual_size),
                bearer: None,
                plugin_dir: &plugin_dir,
                version: "1.0.0",
                entry: "bin/run",
                extra_executables: &["bin/companion"],
                executable: true,
                check: ok,
            },
        )
        .await
        .unwrap();
        assert_eq!(dest, plugin_dir.join("1.0.0"));
        assert_eq!(std::fs::read(dest.join("README")).unwrap(), b"hi");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &str| {
                std::fs::metadata(dest.join(p))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777
            };
            assert_eq!(
                (mode("bin/run"), mode("bin/companion"), mode("README")),
                (0o755, 0o755, 0o644)
            );
        }
        // the same version again replaces it atomically without leaving backup residue
        install(
            &http,
            InstallArgs {
                address: &store_addr,
                at: &at,
                sha256: &sha,
                expected_size: Some(actual_size),
                bearer: None,
                plugin_dir: &plugin_dir,
                version: "1.0.0",
                entry: "bin/run",
                extra_executables: &["bin/companion"],
                executable: true,
                check: ok,
            },
        )
        .await
        .unwrap();
        // a file the plugin's kind refuses is not installed
        let refuse = |_: &Path| -> Result<()> { bail!("not a manifest") };
        let e = install(
            &http,
            InstallArgs {
                address: &store_addr,
                at: &at,
                sha256: &sha,
                expected_size: None,
                bearer: None,
                plugin_dir: &plugin_dir,
                version: "2.0.0",
                entry: "README",
                extra_executables: &[],
                executable: false,
                check: refuse,
            },
        )
        .await;
        assert!(e.unwrap_err().to_string().contains("not a manifest"));
        assert!(!plugin_dir.join("2.0.0").exists());
    }

    #[test]
    fn an_archive_with_a_link_or_a_path_outside_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        type Tar = tar::Builder<flate2::write::GzEncoder<Vec<u8>>>;
        let make = |f: &dyn Fn(&mut Tar)| {
            let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
                Vec::new(),
                flate2::Compression::fast(),
            ));
            f(&mut tar);
            let p = dir.path().join(format!("{}.tar.gz", uuid::Uuid::new_v4()));
            std::fs::write(&p, tar.into_inner().unwrap().finish().unwrap()).unwrap();
            p
        };
        let link = make(&|tar| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_size(0);
            tar.append_link(&mut h, "bin/run", "/bin/sh").unwrap();
        });
        let outside = make(&|tar| {
            let mut h = tar::Header::new_gnu();
            let name = b"../escape";
            h.as_old_mut().name[..name.len()].copy_from_slice(name);
            h.set_size(1);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append(&h, &b"x"[..]).unwrap();
        });
        for (archive, what) in [(link, "other than files"), (outside, "leaves it")] {
            let dest = dir.path().join(format!("out-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dest).unwrap();
            let e = unpack(&archive, &dest).unwrap_err().to_string();
            assert!(e.contains(what), "{e}");
        }
        assert!(!dir.path().join("escape").exists());
    }

    #[test]
    fn unpack_stops_gzip_bomb_and_unpacked_payload_overflow() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("bomb.tar.gz");
        // Compress 256 KiB of zeros (tiny gzip stream, large decompressed stream)
        let zeros = vec![0u8; 256 * 1024];
        archive(&src, &[("bin/zero", 0o644, &zeros)]);

        // 1) Payload limit triggers via checked_add on entry.size()
        let dest1 = dir.path().join("out1");
        std::fs::create_dir_all(&dest1).unwrap();
        let e1 = unpack_with_limits(&src, &dest1, 64 * 1024, 1024 * 1024)
            .unwrap_err()
            .to_string();
        assert!(e1.contains("more than 1 GiB"), "{e1}");

        // 2) Decompressed stream cap triggers before tar finishes reading the gzip bomb
        let dest2 = dir.path().join("out2");
        std::fs::create_dir_all(&dest2).unwrap();
        let e2 = unpack_with_limits(&src, &dest2, 1024 * 1024, 32 * 1024)
            .unwrap_err()
            .to_string();
        assert!(
            e2.contains("decompressed size limit") || e2.contains("not a .tar.gz"),
            "{e2}"
        );
    }
}
