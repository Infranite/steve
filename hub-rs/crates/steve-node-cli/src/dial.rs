//! Pairing, and the dial loop: the Node always dials, the Hub never reaches in.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::json;
use steve_node::LocalNode;
use steve_node_api::NodeId;
use steve_node_wire::handshake::{self, NodeIntro};
use steve_node_wire::identity::{self, Identity};
use steve_node_wire::tls::{self, Trust};
use steve_node_wire::{
    Conn, ConnOptions, HubLink, NodeServer, RemoteFiles, RemoteSecrets, RemoteSink, RemoteTools,
    close,
};

use crate::config::{Home, Pairing, loopback_plaintext_allowed, ws_url};
use crate::tunnel::Tunnel;
use steve_node_wire::tailcat;

pub fn trust(p: &Pairing) -> Result<Trust> {
    // the tunnel's local end: WireGuard to the key the address names stands where TLS would
    if tailcat::parse(&p.hub_url).is_some() {
        return Ok(Trust::LoopbackPlaintext);
    }
    let url = ws_url(&p.hub_url)?;
    tls::policy(
        &url,
        p.pin.as_deref(),
        p.loopback && loopback_plaintext_allowed(),
    )
    .map_err(|e| anyhow!(e))
}

/// The pairing request goes out through reqwest (the `url` crate) and the link through tungstenite
/// (`http::Uri`): both must read the same host out of `hub_url`, the one [`tls::policy`] judged.
fn same_host(hub_url: &str) -> Result<()> {
    let wire = tls::host_of(&ws_url(hub_url)?).map_err(|e| anyhow!(e))?;
    let parsed = reqwest::Url::parse(hub_url).context("the hub url does not parse")?;
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
        bail!("the hub url must not contain userinfo or a fragment");
    }
    let http = parsed
        .host_str()
        .ok_or_else(|| anyhow!("the hub url has no host"))?;
    let http = http
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(http);
    let same = match (
        wire.parse::<std::net::IpAddr>(),
        http.parse::<std::net::IpAddr>(),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => wire.eq_ignore_ascii_case(http),
    };
    if !same {
        bail!("the hub url names two different hosts ({wire} and {http})");
    }
    Ok(())
}

/// TCP connect timeout when opening the HTTP upgrade download connection to the paired Hub.
pub(crate) const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Per-read stall timeout while streaming bytes from `GET /node/upgrades/{operation}`; paired
/// with [`crate::upgrade::BACKOFF_MAX`] (total <= 120 s) so multiple read stalls can retry within
/// the 10-minute stall window without imposing a fixed total download ceiling.
pub(crate) const DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Short timeout for best-effort `POST /node/upgrades/{operation}/progress` reports.
pub(crate) const PROGRESS_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// Short timeout for pairing and key-rotation control requests.
const CONTROL_HTTP_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug)]
pub(crate) struct UpgradeHttpOpenError {
    pub(crate) kind: steve_node_api::NodeUpgradeTransientError,
    pub(crate) source: anyhow::Error,
}

impl UpgradeHttpOpenError {
    fn new(kind: steve_node_api::NodeUpgradeTransientError, source: anyhow::Error) -> Self {
        Self { kind, source }
    }
}

impl std::fmt::Display for UpgradeHttpOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.source, f)
    }
}

impl std::error::Error for UpgradeHttpOpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

fn client_with_trust(
    trust: &Trust,
    mut b: reqwest::ClientBuilder,
) -> std::result::Result<reqwest::Client, UpgradeHttpOpenError> {
    if let Some(cfg) = tls::client_config(trust).map_err(|e| {
        UpgradeHttpOpenError::new(
            steve_node_api::NodeUpgradeTransientError::TlsError,
            anyhow!(e),
        )
    })? {
        b = b.use_preconfigured_tls((*cfg).clone());
    }
    b.build().map_err(|e| {
        UpgradeHttpOpenError::new(
            steve_node_api::NodeUpgradeTransientError::ConnectFailed,
            anyhow!(e),
        )
    })
}

fn http(trust: &Trust) -> Result<reqwest::Client> {
    client_with_trust(
        trust,
        reqwest::Client::builder().timeout(CONTROL_HTTP_TIMEOUT),
    )
    .map_err(|e| e.source)
}

async fn resolve_http_target(
    hub_url: &str,
    pin: Option<&str>,
    plain_ok: bool,
    tailcat_program: Option<&Path>,
) -> std::result::Result<(Trust, String, Option<Tunnel>), UpgradeHttpOpenError> {
    let tunnel = match tailcat::parse(hub_url) {
        Some((addr, port)) => Some(
            match tailcat_program {
                Some(prog) => Tunnel::open_with(prog, addr, port).await,
                None => Tunnel::open(addr, port).await,
            }
            .map_err(|e| {
                UpgradeHttpOpenError::new(
                    steve_node_api::NodeUpgradeTransientError::TunnelFailed,
                    e,
                )
            })?,
        ),
        None => None,
    };
    let (trust, base) = match &tunnel {
        Some(t) => (Trust::LoopbackPlaintext, t.url.clone()),
        None => {
            let ws = ws_url(hub_url).map_err(|e| {
                UpgradeHttpOpenError::new(
                    steve_node_api::NodeUpgradeTransientError::ConnectFailed,
                    e,
                )
            })?;
            let trust = tls::policy(&ws, pin, plain_ok).map_err(|e| {
                UpgradeHttpOpenError::new(
                    steve_node_api::NodeUpgradeTransientError::TlsError,
                    anyhow!(e),
                )
            })?;
            same_host(hub_url).map_err(|e| {
                UpgradeHttpOpenError::new(
                    steve_node_api::NodeUpgradeTransientError::ConnectFailed,
                    e,
                )
            })?;
            (trust, hub_url.trim_end_matches('/').to_string())
        }
    };
    Ok((trust, base.trim_end_matches('/').to_string(), tunnel))
}

/// How this machine reaches `hub_url` over HTTP: a client, the base to address, and the tunnel
/// (over tailcat) that must live as long as the requests.
async fn hub_http(
    hub_url: &str,
    pin: Option<&str>,
    plain_ok: bool,
) -> Result<(reqwest::Client, String, Option<Tunnel>)> {
    let (trust, base, tunnel) = resolve_http_target(hub_url, pin, plain_ok, None)
        .await
        .map_err(|e| e.source)?;
    Ok((http(&trust)?, base, tunnel))
}

pub(crate) struct HubUpgradeHttp {
    pub(crate) download: reqwest::Client,
    pub(crate) progress: reqwest::Client,
    pub(crate) base: String,
    pub(crate) tunnel: Option<Tunnel>,
}

/// Opens the upgrade HTTP download + progress clients targeting solely the paired Hub (via the
/// tailcat tunnel when `hub_url` is `tailcat:<addr>:<port>`). Uses per-read timeout without any
/// total transfer ceiling and disables redirects so signed requests never leave the paired Hub.
pub(crate) async fn hub_upgrade_http(
    hub_url: &str,
    pin: Option<&str>,
    plain_ok: bool,
    connect_timeout: Duration,
    read_timeout: Duration,
    tailcat_program: Option<&Path>,
) -> std::result::Result<HubUpgradeHttp, UpgradeHttpOpenError> {
    let (trust, base, tunnel) =
        resolve_http_target(hub_url, pin, plain_ok, tailcat_program).await?;
    let download = client_with_trust(
        &trust,
        reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .read_timeout(read_timeout)
            .redirect(reqwest::redirect::Policy::none()),
    )?;
    let progress = client_with_trust(
        &trust,
        reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .timeout(PROGRESS_HTTP_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none()),
    )?;
    Ok(HubUpgradeHttp {
        download,
        progress,
        base,
        tunnel,
    })
}

/// Replaces this Node's key (M4): the new key is made and kept aside, both keys sign the change
/// at the Hub, and only once the Hub took it does the new key replace the old one (the old one is
/// kept as `identity.key.previous`). The running Node is refused with its old key from then on and
/// must be restarted. Returns the new fingerprint.
pub async fn rotate(home: &Home) -> Result<String> {
    let p = home.pairing()?;
    let old = Identity::load(&home.identity()).context("identity key")?;
    let next_path = home.identity().with_extension("key.next");
    let _ = std::fs::remove_file(&next_path);
    let new = Identity::generate()?;
    new.save(&next_path)?;
    let msg = identity::rotate_message(&p.hub_id, &p.node_id, &old.public(), &new.public());
    let (client, base, _tunnel) = hub_http(
        &p.hub_url,
        p.pin.as_deref(),
        p.loopback && loopback_plaintext_allowed(),
    )
    .await?;
    let sent = client
        .post(format!("{base}/node/rotate"))
        .json(&json!({
            "node_id": p.node_id,
            "new_pubkey": hex::encode(new.public()),
            "sig_old": hex::encode(old.sign(&msg)),
            "sig_new": hex::encode(new.sign(&msg)),
        }))
        .send()
        .await
        .context("reaching the hub");
    let res = match sent {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            let _ = std::fs::remove_file(&next_path);
            bail!("the hub refused the new key ({})", r.status());
        }
        Err(e) => {
            let _ = std::fs::remove_file(&next_path);
            return Err(e);
        }
    };
    let previous = home.identity().with_extension("key.previous");
    let _ = std::fs::remove_file(&previous);
    std::fs::rename(home.identity(), &previous).context("keeping the old key")?;
    std::fs::rename(&next_path, home.identity()).context("putting the new key in place")?;
    let v: serde_json::Value = res.json().await.unwrap_or_default();
    Ok(v["fingerprint"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| new.fingerprint()))
}

/// Claims `code` at the Hub with a new (or the existing) key; the Node is pending until its owner
/// confirms the fingerprint this prints.
pub async fn pair(
    home: &Home,
    hub_url: &str,
    code: &str,
    pin: Option<String>,
    name: &str,
) -> Result<Pairing> {
    let hub_url = hub_url.trim_end_matches('/').to_string();
    let plain = hub_url.starts_with("http://");
    // over tailcat: the request goes to the tunnel's local end, the pairing keeps the address
    let (client, base, _tunnel) = hub_http(
        &hub_url,
        pin.as_deref(),
        plain && loopback_plaintext_allowed(),
    )
    .await?;
    let id = match Identity::load(&home.identity()) {
        Ok(id) => id,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let id = Identity::generate()?;
            id.save(&home.identity())?;
            id
        }
        Err(e) => return Err(e).context("identity key"),
    };
    let pubkey = id.public();
    let sig = id.sign(&identity::pair_message(code, &pubkey));
    let res = client
        .post(format!("{base}/node/pair"))
        .json(&json!({
            "code": code,
            "pubkey": hex::encode(pubkey),
            "name": name,
            "sig": hex::encode(sig),
        }))
        .send()
        .await
        .context("reaching the hub")?;
    if !res.status().is_success() {
        bail!("the hub refused the pairing ({})", res.status());
    }
    let v: serde_json::Value = res.json().await?;
    let field = |k: &str| {
        v[k].as_str()
            .map(str::to_string)
            .ok_or_else(|| anyhow!("the hub's answer has no {k}"))
    };
    let p = Pairing {
        hub_url,
        node_id: field("node_id")?,
        hub_id: field("hub_id")?,
        pin,
        loopback: plain,
        // a Hub of an earlier release has none: remembered from its first signed welcome then
        hub_key: v["hub_key"]
            .as_str()
            .filter(|k| key_of(k).is_some())
            .map(str::to_string),
        name: name.into(),
    };
    home.save_pairing(&p)?;
    Ok(p)
}

/// Opens this machine's LocalNode and keeps it linked to the Hub until refused.
pub async fn run(home: &Home) -> Result<()> {
    let p = home.pairing()?;
    let id = Identity::load(&home.identity()).context("identity key")?;
    let trust = trust(&p)?;
    let node_id = NodeId::new(p.node_id.clone()).map_err(|_| anyhow!("bad node id"))?;
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("installing the termination signal handler")?;
    let stopping = async {
        #[cfg(unix)]
        tokio::select! {
            r = tokio::signal::ctrl_c() => r.context("waiting for Ctrl-C"),
            _ = terminate.recv() => Ok(()),
        }
        #[cfg(not(unix))]
        tokio::signal::ctrl_c().await.context("waiting for Ctrl-C")
    };
    let node = LocalNode::open(home.node_config(node_id)?).map_err(|e| anyhow!("{e}"))?;
    node.enable_policy_control(
        home.0.clone(),
        steve_node::REMOTE_EXEC_CAPACITY,
        steve_node::REMOTE_JOB_CAPACITY,
        crate::policy_ipc::default_notifier(),
    );
    let _policy_socket = match crate::policy_ipc::PolicySocket::start(&home.0, node.clone()) {
        Ok(sock) => Some(sock),
        Err(error) => {
            tracing::warn!("local policy IPC socket unavailable: {error:#}");
            None
        }
    };
    if let Some(build) = crate::upgrade::own_build() {
        node.set_build(build);
    }
    #[cfg(target_os = "macos")]
    let _setup_probe = match crate::file_access::SetupProbe::start(&home.0, node.clone()) {
        Ok(probe) => probe,
        Err(error) => {
            tracing::warn!("file-access setup unavailable: {error:#}");
            None
        }
    };
    // installed as a service from a release: its Hub may upgrade it
    if let Some(u) = crate::upgrade::ServiceUpgrader::detect(&home.0) {
        node.set_upgrader(u);
    }
    // ... and remove it from this machine
    let remover = crate::remove::ServiceRemover::detect(&home.0);
    if let Some(r) = &remover {
        node.set_remover(r.clone());
    }
    let dropped = remover.map(|r| r.dropped());
    let serving = serve_at(node.clone(), Some(Home(home.0.clone())), &p, &id, &trust);
    let serving = async {
        let Some(dropped) = dropped else {
            return serving.await;
        };
        tokio::select! {
            r = serving => r,
            // a removal the Hub confirmed: the link goes with the dial future, and the process
            // waits for the removal's helper to stop its service (it does not exit by itself,
            // which the service manager would answer with a restart)
            _ = dropped.notified() => {
                tracing::info!("removed from this machine by the hub: link dropped, waiting to be stopped");
                std::future::pending().await
            }
        }
    };
    run_until(&node, serving, stopping).await
}

/// [`run`] for a Node whose pairing and trust its host gives (the Hub's own Node in a process of
/// its own, B1): linked until Ctrl-C, SIGTERM or the host retires the installation, then shut down
/// as a `steve-node` is. `home` holds the last link failure ([`LINK_STATUS`]) for its Hub to show.
pub async fn serve_until_stopped(
    node: LocalNode,
    home: Option<&Path>,
    p: &Pairing,
    id: &Identity,
    trust: &Trust,
    retired: impl std::future::Future<Output = ()>,
) -> Result<()> {
    if let Some(build) = crate::upgrade::own_build() {
        node.set_build(build);
    }
    #[cfg(target_os = "macos")]
    let _setup_probe =
        home.and_then(
            |dir| match crate::file_access::SetupProbe::start(dir, node.clone()) {
                Ok(probe) => probe,
                Err(error) => {
                    tracing::warn!("local node file-access setup socket unavailable: {error:#}");
                    None
                }
            },
        );
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("installing the termination signal handler")?;
    let signal = async {
        #[cfg(unix)]
        tokio::select! {
            r = tokio::signal::ctrl_c() => r.context("waiting for Ctrl-C"),
            _ = terminate.recv() => Ok(()),
        }
        #[cfg(not(unix))]
        tokio::signal::ctrl_c().await.context("waiting for Ctrl-C")
    };
    let status = LinkStatus(home.map(|h| h.join(LINK_STATUS)));
    run_until(
        &node,
        serve_with(node.clone(), None, status, p, id, trust, true),
        async {
            tokio::select! {
                r = signal => r,
                _ = retired => Ok(()),
            }
        },
    )
    .await
}

fn key_of(hex_key: &str) -> Option<[u8; 32]> {
    hex::decode(hex_key).ok()?.try_into().ok()
}

/// Keeps the pins the Hub announced in its signed welcome (L4), when they changed.
fn remember_pins(home: &Home, pins: &str) {
    let saved = home.pairing().and_then(|mut p| {
        if p.pin.as_deref() != Some(pins) {
            p.pin = Some(pins.to_string());
            home.save_pairing(&p)?;
            tracing::info!("the hub's certificate pins are now {pins}");
        }
        Ok(())
    });
    if let Err(e) = saved {
        tracing::warn!("keeping the hub's pins: {e:#}");
    }
}

/// Keeps the Hub's identity key in the pairing, the first time a welcome proves one.
fn remember(home: &Home, key: [u8; 32]) {
    let saved = home.pairing().and_then(|mut p| {
        if p.hub_key.is_none() {
            p.hub_key = Some(hex::encode(key));
            home.save_pairing(&p)?;
            tracing::info!("remembered the hub's identity key; welcomes it did not sign are refused from now on");
        }
        Ok(())
    });
    if let Err(e) = saved {
        tracing::warn!("keeping the hub's identity key: {e:#}");
    }
}

/// Dropping the dial future first closes its connection and stops new commands. Shutdown then
/// joins owned work and records uncertain outcomes; an interrupted turn is never called finished.
async fn run_until(
    node: &LocalNode,
    serving: impl std::future::Future<Output = Result<()>>,
    stopping: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    let r = tokio::select! {
        biased;
        r = stopping => r,
        r = serving => r,
    };
    node.shutdown().await;
    tracing::info!("node shutdown completed; unresolved outcomes remain in its journal");
    r
}

/// A cancelled dial future must not leave Conn's reader accepting requests in the background.
struct CloseLink(Arc<HubLink>);

impl Drop for CloseLink {
    fn drop(&mut self) {
        if let Some(conn) = self.0.current() {
            conn.close(None, close::GOODBYE, "node stopping");
        }
        self.0.set(None);
    }
}

pub struct AbortTask(tokio::task::JoinHandle<()>);

impl Drop for AbortTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Pushes a `"policy_changed"` control frame to the Hub whenever local `policy.json` or pending
/// proposals change, without waiting for reconnect or a periodic poll.
pub fn spawn_policy_forwarder(node: LocalNode, link: Arc<HubLink>) -> AbortTask {
    let mut rx = node.subscribe_policy_changes();
    AbortTask(tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    if let Some(conn) = link.current()
                        && !conn.is_upgrade()
                    {
                        conn.notify("policy_changed", serde_json::json!({}));
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    }))
}

/// The dial loop around an open LocalNode. Returns only when the Hub refuses this Node (revoked,
/// unknown, wrong Hub); every other failure is retried with backoff, the journal keeping what
/// happened meanwhile.
pub async fn serve(node: LocalNode, p: &Pairing, id: &Identity, trust: &Trust) -> Result<()> {
    serve_at(node, None, p, id, trust).await
}

/// [`serve`], keeping in `home`'s pairing the Hub key a first signed welcome proves, and in its
/// [`LINK_STATUS`] why the last link failed.
pub async fn serve_at(
    node: LocalNode,
    home: Option<Home>,
    p: &Pairing,
    id: &Identity,
    trust: &Trust,
) -> Result<()> {
    let status = LinkStatus(home.as_ref().map(|h| h.0.join(LINK_STATUS)));
    serve_with(node, home, status, p, id, trust, false).await
}

pub use steve_node_wire::LINK_STATUS;

/// Why the Node in `home` could not link last, and when (ms): `None` once it linked.
pub fn link_status(home: &Path) -> Option<(i64, String)> {
    let bytes = std::fs::read(home.join(LINK_STATUS)).ok()?;
    steve_node_wire::parse_link_status(&bytes)
}

/// Where the dial loop notes how linking went ([`LINK_STATUS`]); `None`: nowhere.
struct LinkStatus(Option<PathBuf>);

impl LinkStatus {
    fn failed(&self, why: &str) {
        let Some(path) = &self.0 else { return };
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        let body = json!({ "at": at, "error": why }).to_string();
        let tmp = path.with_extension("json.tmp");
        if let Err(e) = std::fs::write(&tmp, body).and_then(|_| std::fs::rename(&tmp, path)) {
            tracing::warn!("noting the link failure in {}: {e}", path.display());
        }
    }

    fn linked(&self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
            // a release the Hub switched this Node to is through once it links
            if let Some(home) = path.parent() {
                crate::upgrade::note_linked(home);
            }
        }
    }
}

/// Initial retry delay between dial attempts, reset after any link step returns `Ok`.
const INITIAL_BACKOFF: Duration = Duration::from_millis(200);
/// Maximum exponential backoff between dial attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

type Transport = (steve_node_wire::FrameSink, steve_node_wire::FrameStream);

/// The fault last acknowledged (`noted`) by the Hub, and when.
///
/// Invariant: remembered only after receiving `noted` for a report, and forgotten on any
/// completed handshake (`Normal` or `Upgrade`).
#[derive(Default)]
struct ToldFault(std::sync::Mutex<Option<(String, std::time::Instant)>>);

impl ToldFault {
    fn should_report(&self, fault: &str, now: std::time::Instant) -> bool {
        let guard = self.0.lock().unwrap();
        match guard.as_ref() {
            None => true,
            Some((last, at)) => last != fault || now.saturating_duration_since(*at) >= RETELL,
        }
    }

    fn remember(&self, fault: String, at: std::time::Instant) {
        *self.0.lock().unwrap() = Some((fault, at));
    }

    fn forget(&self) {
        *self.0.lock().unwrap() = None;
    }
}

struct DialLoop<'a> {
    node: &'a LocalNode,
    server: &'a Arc<NodeServer<LocalNode>>,
    link: &'a Arc<HubLink>,
    node_id: &'a NodeId,
    pairing: &'a Pairing,
    id: &'a Identity,
    home: Option<&'a Home>,
    status: &'a LinkStatus,
    known: std::sync::Mutex<Option<HubKey>>,
    // what the next link trusts: a pinned Hub may announce new pins (L4)
    pins_now: std::sync::Mutex<Option<String>>,
    trust_now: std::sync::Mutex<Trust>,
    told: ToldFault,
    backoff: Duration,
}

impl DialLoop<'_> {
    async fn step<C, Fut>(
        &mut self,
        url: Result<String>,
        now: &(dyn Fn() -> std::time::Instant + Sync),
        connect: &C,
    ) -> Result<()>
    where
        C: Fn(String, Trust) -> Fut + Sync,
        Fut: std::future::Future<Output = std::result::Result<Transport, String>> + Send,
    {
        let linked = match &url {
            Ok(url) => {
                let key = *self.known.lock().unwrap();
                let learnt = |k| learn_hub_key(&self.known, self.home, k);
                let pins_learnt = |pins: Vec<String>| {
                    learn_hub_pins(&self.pins_now, &self.trust_now, self.home, pins);
                };
                let hub = HubOf {
                    id: &self.pairing.hub_id,
                    key,
                    learnt: &learnt,
                    pinned: self.pins_now.lock().unwrap().is_some(),
                    pins_learnt: &pins_learnt,
                };
                let trust = self.trust_now.lock().unwrap().clone();
                let on_linked = |mode| {
                    // Forget the last reported fault at handshake completion so any fault after
                    // recovery is reported again inside RETELL (matching the Hub clearing failures
                    // when installing any link).
                    self.told.forget();
                    // A Mode::Upgrade link can fetch an upgrade, but is not proof the new build is healthy.
                    if mode == steve_node_api::upgrade_v1::Mode::Normal {
                        self.status.linked();
                    }
                };
                link_once(
                    self.node,
                    self.server,
                    self.link,
                    url,
                    self.node_id,
                    hub,
                    self.id,
                    &trust,
                    &on_linked,
                    connect,
                )
                .await
            }
            Err(e) => Err(Stop::Retry(format!("{e:#}"))),
        };
        // a fault the Hub could not see from its side: told in place of a hello, so its owner
        // sees it on the devices page; again when it changes or every few minutes (a Hub restart
        // forgets it)
        if let (Err(Stop::Fault(e)), Ok(url)) = (&linked, &url)
            && self.told.should_report(e, now())
        {
            let trust = self.trust_now.lock().unwrap().clone();
            if let Some(reported) =
                report_link_fault(connect, url, &trust, self.node_id, self.pairing, self.id, e)
                    .await
            {
                self.told.remember(reported, now());
            }
        }
        record_dial_result(linked, self.status, self.link, &mut self.backoff)?;
        self.link.set(None);
        Ok(())
    }
}

async fn serve_with(
    node: LocalNode,
    home: Option<Home>,
    status: LinkStatus,
    p: &Pairing,
    id: &Identity,
    trust: &Trust,
    colocated: bool,
) -> Result<()> {
    let link = HubLink::new();
    let _close_link = CloseLink(link.clone());
    let _policy_forwarder = spawn_policy_forwarder(node.clone(), link.clone());
    node.connect(
        Arc::new(RemoteSink(link.clone())),
        Some(Arc::new(RemoteFiles(link.clone()))),
    );
    node.connect_secrets(Arc::new(RemoteSecrets(link.clone())));
    node.connect_tools(Arc::new(RemoteTools(link.clone())))
        .await
        .context("tool endpoint")?;
    let over = tailcat::parse(&p.hub_url).map(|(a, port)| (a.to_string(), port));
    let fixed = match over {
        None => Some(ws_url(&p.hub_url)?),
        Some(_) => None,
    };
    let node_id = NodeId::new(p.node_id.clone()).map_err(|_| anyhow!("bad node id"))?;
    let server = if colocated {
        NodeServer::colocated(Arc::new(node.clone()))
    } else {
        let gate_node = node.clone();
        NodeServer::with_project_ops_gate(Arc::new(node.clone()), move || {
            gate_node.allows_project_ops()
        })
    };
    let mut dial = DialLoop {
        node: &node,
        server: &server,
        link: &link,
        node_id: &node_id,
        pairing: p,
        id,
        home: home.as_ref(),
        status: &status,
        known: std::sync::Mutex::new(p.hub_key.as_deref().and_then(key_of)),
        pins_now: std::sync::Mutex::new(p.pin.clone()),
        trust_now: std::sync::Mutex::new(trust.clone()),
        told: ToldFault::default(),
        backoff: INITIAL_BACKOFF,
    };
    loop {
        // over tailcat, a new tunnel for every link: one whose far end went away (a Hub restart)
        // can stay up and lead nowhere
        let mut tunnel = None;
        let url = dial_address(&fixed, &over, &mut tunnel).await;
        let result = dial.step(url, &std::time::Instant::now, &connect_ws).await;
        drop(tunnel);
        result?;
        // spread out: every Node of a restarted Hub dials again at once otherwise
        tokio::time::sleep(steve_node_wire::jitter(dial.backoff)).await;
        dial.backoff = (dial.backoff * 2).min(MAX_BACKOFF);
    }
}

/// Resolve this attempt's URL, retaining any new tunnel until the caller drops it.
async fn dial_address(
    fixed: &Option<String>,
    over: &Option<(String, u16)>,
    tunnel: &mut Option<Tunnel>,
) -> Result<String> {
    match (fixed, over) {
        (Some(url), _) => Ok(url.clone()),
        (None, Some((addr, port))) => match Tunnel::open(addr, *port).await {
            Ok(t) => ws_url(&tunnel.insert(t).url),
            Err(e) => Err(e),
        },
        (None, None) => unreachable!(),
    }
}

/// Record whether a fault report reached the Hub; the caller owns the retell clock gate.
async fn report_link_fault<C, Fut>(
    connect: &C,
    url: &str,
    trust: &Trust,
    node_id: &NodeId,
    p: &Pairing,
    id: &Identity,
    e: &str,
) -> Option<String>
where
    C: Fn(String, Trust) -> Fut + Sync,
    Fut: std::future::Future<Output = std::result::Result<Transport, String>> + Send,
{
    match tell_hub(connect, url, trust, node_id, &p.hub_id, id, e).await {
        Ok(()) => Some(e.to_string()),
        Err(why) => {
            tracing::info!("telling the hub why the link failed: {why}");
            None
        }
    }
}

/// Persist the link result and stop only on an explicit refusal.
fn record_dial_result(
    linked: Result<(), Stop>,
    status: &LinkStatus,
    link: &HubLink,
    backoff: &mut Duration,
) -> Result<()> {
    match linked {
        Ok(()) => *backoff = INITIAL_BACKOFF,
        Err(Stop::Refused(e)) => {
            link.set(None);
            status.failed(&format!("the hub refused this node: {e}"));
            bail!("the hub refused this node: {e}");
        }
        Err(Stop::Retry(e)) => {
            status.failed(&e);
            tracing::info!("hub link: {e}");
        }
        // dialling again alone will not mend it: say so where it is seen
        Err(Stop::Fault(e)) => {
            status.failed(&e);
            tracing::error!("hub link failed, trying again: {e}");
        }
    }
    Ok(())
}

type HubKey = [u8; 32];

/// Keep a newly proved Hub identity before persisting it in this Node's pairing.
fn learn_hub_key(known: &std::sync::Mutex<Option<HubKey>>, home: Option<&Home>, k: HubKey) {
    *known.lock().unwrap() = Some(k);
    if let Some(h) = home {
        remember(h, k);
    }
}

/// Accept changed, valid pins and keep in-memory trust and the pairing in the same order.
fn learn_hub_pins(
    pins_now: &std::sync::Mutex<Option<String>>,
    trust_now: &std::sync::Mutex<Trust>,
    home: Option<&Home>,
    pins: Vec<String>,
) {
    let joined = pins.join(",");
    if pins_now.lock().unwrap().as_deref() == Some(joined.as_str()) {
        return;
    }
    match tls::parse_pins(&joined) {
        Ok(t) => {
            *trust_now.lock().unwrap() = t;
            *pins_now.lock().unwrap() = Some(joined.clone());
            if let Some(h) = home {
                remember_pins(h, &joined);
            }
        }
        Err(e) => tracing::warn!("the hub announced pins that do not parse: {e}"),
    }
}

/// Connecting and upgrading one link.
const CONNECT: Duration = Duration::from_secs(30);
/// How often the same link fault is told to the Hub again.
const RETELL: Duration = Duration::from_secs(300);

async fn connect_ws(url: String, trust: Trust) -> std::result::Result<Transport, String> {
    tokio::time::timeout(CONNECT, tls::connect(&url, &trust))
        .await
        .map_err(|_| format!("no answer from the hub within {}s", CONNECT.as_secs()))?
        .map_err(|e| e.to_string())
}

/// Tells the Hub at `url` why this Node could not link (a handshake `report` instead of a hello),
/// on a connection of its own that links nothing.
async fn tell_hub<C, Fut>(
    connect: &C,
    url: &str,
    trust: &Trust,
    node_id: &NodeId,
    hub_id: &str,
    id: &Identity,
    why: &str,
) -> Result<(), String>
where
    C: Fn(String, Trust) -> Fut + Sync,
    Fut: std::future::Future<Output = std::result::Result<Transport, String>> + Send,
{
    let (mut sink, mut stream) = connect(url.to_owned(), trust.clone()).await?;
    handshake::report(&mut sink, &mut stream, node_id, id, Some(hub_id), why)
        .await
        .map_err(|e| e.to_string())
}

#[derive(Debug, PartialEq)]
enum Stop {
    Refused(String),
    /// The link dropped or the Hub was away: dialled again, quietly.
    Retry(String),
    /// Something on either side failed (`internal`: a hello over its limit, a Hub whose store
    /// failed; `invalid`): dialled again too, but logged as an error, since it may never pass.
    Fault(String),
}

/// Only a verdict ends the loop: `denied` (unknown, pending, revoked, another Hub) or no common
/// protocol. A Hub that could not decide (`internal`: its store failed, the handshake timed out)
/// or a link that dropped is dialled again: a healthy Node must not stop over a busy Hub.
fn stop_for(e: &handshake::Refused) -> Stop {
    if e.code == handshake::DENIED || e.code == "unsupported" {
        Stop::Refused(e.to_string())
    } else if e.code == "offline" {
        Stop::Retry(e.to_string())
    } else {
        Stop::Fault(e.to_string())
    }
}

/// The Hub this Node paired with: its id, its identity key when known, and what to do when a
/// welcome first proves one.
struct HubOf<'a> {
    id: &'a str,
    key: Option<[u8; 32]>,
    learnt: &'a (dyn Fn([u8; 32]) + Sync),
    /// This Node pinned the Hub's certificate: it takes the pins a signed welcome announces.
    pinned: bool,
    pins_learnt: &'a (dyn Fn(Vec<String>) + Sync),
}

#[allow(clippy::too_many_arguments)]
async fn link_once<C, Fut>(
    node: &LocalNode,
    server: &Arc<NodeServer<LocalNode>>,
    link: &Arc<HubLink>,
    url: &str,
    node_id: &NodeId,
    hub: HubOf<'_>,
    id: &Identity,
    trust: &Trust,
    linked: &(dyn Fn(steve_node_api::upgrade_v1::Mode) + Sync),
    connect: &C,
) -> Result<(), Stop>
where
    C: Fn(String, Trust) -> Fut + Sync,
    Fut: std::future::Future<Output = std::result::Result<Transport, String>> + Send,
{
    // the TCP connect alone proves little (a tunnel's local end, a proxy): the upgrade is bounded too
    let (mut sink, mut stream) = connect(url.to_owned(), trust.clone())
        .await
        .map_err(Stop::Retry)?;
    let (_, welcome) = handshake::dial(
        &mut sink,
        &mut stream,
        NodeIntro {
            node: node_id,
            identity: id,
            incarnation: node.incarnation(),
            hub_id: Some(hub.id),
            hub_key: hub.key,
        },
    )
    .await
    .map_err(|e| stop_for(&e))?;
    // checked by dial: a welcome's key holds; kept the first time (trust on first use)
    let signed = key_of(&welcome.hub_key);
    if hub.key.is_none()
        && let Some(k) = signed
    {
        (hub.learnt)(k);
    }
    if hub.pinned && signed.is_some() && !welcome.pins.is_empty() {
        (hub.pins_learnt)(welcome.pins.clone());
    }
    let mode = steve_node_api::upgrade_v1::Mode::between(steve_node_api::PROTOCOL, welcome.proto);
    let conn = Conn::spawn(
        sink,
        stream,
        welcome.generation,
        server.clone(),
        ConnOptions {
            heartbeat: Duration::from_millis(welcome.heartbeat_ms.max(1000)),
            dead_after: Duration::from_millis(welcome.heartbeat_ms.max(1000) * 3),
            side: "n",
            mode,
        },
    );
    tracing::info!(generation = welcome.generation, ?mode, "linked to the hub");
    linked(mode);
    link.set(Some(conn.clone()));
    let (code, reason) = conn.closed().await;
    link.set(None);
    tracing::info!(code, reason, "hub link closed");
    // a fenced link only means a newer one of ours took over; a revoked Node is refused at the
    // next hello
    if code == close::DENIED {
        return Err(Stop::Retry("revoked or refused".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(code: &str) -> handshake::Refused {
        handshake::Refused {
            code: code.into(),
            detail: String::new(),
        }
    }

    /// The service's stop path cancels a live connection, then lets another process open the
    /// same Node home. Dropping the serving future alone leaves LocalNode's owned tasks alive.
    #[tokio::test]
    async fn stopping_closes_the_connection_and_releases_the_node_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().into());
        let config = || {
            home.node_config(NodeId::new("shutdown-test").unwrap())
                .unwrap()
        };
        let node = LocalNode::open(config()).unwrap();
        let link = HubLink::new();
        let (wire, _peer) = steve_node_wire::testkit::pair();
        let conn = Conn::spawn(
            wire.sink,
            wire.stream,
            1,
            NodeServer::new(Arc::new(node.clone())),
            ConnOptions::default(),
        );
        link.set(Some(conn.clone()));
        let (started, waiting) = tokio::sync::oneshot::channel();
        let serving = {
            let link = link.clone();
            async move {
                let _close_link = CloseLink(link);
                started.send(()).unwrap();
                std::future::pending::<Result<()>>().await
            }
        };
        let stopping = async {
            waiting.await.unwrap();
            Ok(())
        };
        tokio::time::timeout(Duration::from_secs(5), run_until(&node, serving, stopping))
            .await
            .expect("stop must finish")
            .unwrap();
        assert!(link.current().is_none());
        assert!(conn.is_closed());
        drop(conn);
        drop(node);
        // The connection's reader releases its handler asynchronously after close.
        let again = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match LocalNode::open(config()) {
                    Ok(node) => break node,
                    Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .expect("the stopped service must release its home lock");
        again.shutdown().await;
    }

    #[tokio::test]
    async fn a_dial_failure_is_preserved_after_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().into());
        let config = || {
            home.node_config(NodeId::new("refusal-test").unwrap())
                .unwrap()
        };
        let node = LocalNode::open(config()).unwrap();
        let error = run_until(
            &node,
            async { bail!("the hub refused this node") },
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "the hub refused this node");
        drop(node);
        let again = LocalNode::open(config()).expect("failed dial must release its home lock");
        again.shutdown().await;
    }

    /// Why the last link failed is kept in the home until a link succeeds.
    #[test]
    fn the_last_link_failure_is_noted_until_it_links() {
        let dir = tempfile::tempdir().unwrap();
        let status = LinkStatus(Some(dir.path().join(LINK_STATUS)));
        assert_eq!(link_status(dir.path()), None);
        status.failed("internal: control message hello is 69214 bytes, over the 65536 limit");
        let (at, why) = link_status(dir.path()).unwrap();
        assert!(at > 0);
        assert!(why.contains("hello is 69214 bytes"), "{why}");
        status.linked();
        assert_eq!(link_status(dir.path()), None);
        LinkStatus(None).failed("nowhere");
    }

    #[test]
    fn only_a_verdict_stops_the_node() {
        assert!(matches!(stop_for(&r(handshake::DENIED)), Stop::Refused(_)));
        assert!(matches!(stop_for(&r("unsupported")), Stop::Refused(_)));
        assert!(matches!(stop_for(&r("offline")), Stop::Retry(_)));
        // a hello over its limit fails the same way every time: an error, still dialled again
        for code in [handshake::INTERNAL, "invalid"] {
            assert!(matches!(stop_for(&r(code)), Stop::Fault(_)), "{code}");
        }
    }

    /// M2: the pairing request and the link go to the same host, or pairing stops before either.
    #[test]
    fn pairing_reads_one_host() {
        for ok in [
            "http://127.0.0.1:7777",
            "http://[::1]:7777",
            "https://hub.example",
            "https://Hub.Example:8443/steve",
        ] {
            assert!(same_host(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://evil.example#@127.0.0.1:7777",
            "http://user@127.0.0.1:7777",
            "http://evil.example%40127.0.0.1",
            "https://hub.example/#frag",
            "http://127.0.0.1\\@evil.example",
        ] {
            assert!(same_host(bad).is_err(), "{bad}");
        }
    }

    struct FakeClock(std::sync::Mutex<std::time::Instant>);

    impl FakeClock {
        fn new(start: std::time::Instant) -> Self {
            Self(std::sync::Mutex::new(start))
        }

        fn advance(&self, d: Duration) {
            *self.0.lock().unwrap() += d;
        }

        fn now(&self) -> std::time::Instant {
            *self.0.lock().unwrap()
        }
    }

    struct NoopHandler;

    #[async_trait::async_trait]
    impl steve_node_wire::Handler for NoopHandler {
        async fn handle(
            &self,
            _method: &str,
            _p: serde_json::Value,
        ) -> steve_node_api::ApiResult<serde_json::Value> {
            Ok(serde_json::Value::Null)
        }
    }

    enum HubAction {
        FailAdmit(&'static str),
        MalformedChallenge,
        AcceptReport,
        RejectReport,
        Link { proto: u32, close_code: u16 },
    }

    struct MockAdmission {
        node_pubkey: [u8; 32],
        allow_key: bool,
        admit_result: std::result::Result<Option<handshake::Admitted>, String>,
    }

    #[async_trait::async_trait]
    impl handshake::Admission for MockAdmission {
        async fn key(&self, _node: &NodeId) -> std::result::Result<Option<[u8; 32]>, String> {
            Ok(self.allow_key.then_some(self.node_pubkey))
        }

        async fn admit(
            &self,
            _hello: &handshake::Hello,
        ) -> std::result::Result<Option<handshake::Admitted>, String> {
            self.admit_result.clone()
        }
    }

    struct ScriptedHub {
        hub_id: String,
        hub_identity: Arc<Identity>,
        node_pubkey: [u8; 32],
        actions: std::sync::Mutex<std::collections::VecDeque<HubAction>>,
        handles: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
        reports: Arc<std::sync::Mutex<Vec<String>>>,
        rejected: Arc<std::sync::atomic::AtomicUsize>,
        generation: std::sync::atomic::AtomicU64,
    }

    impl ScriptedHub {
        fn new(hub_id: &str, node_pubkey: [u8; 32], actions: Vec<HubAction>) -> Arc<Self> {
            Arc::new(Self {
                hub_id: hub_id.to_string(),
                hub_identity: Arc::new(Identity::generate().unwrap()),
                node_pubkey,
                actions: std::sync::Mutex::new(actions.into()),
                handles: std::sync::Mutex::new(Vec::new()),
                reports: Arc::new(std::sync::Mutex::new(Vec::new())),
                rejected: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                generation: std::sync::atomic::AtomicU64::new(1),
            })
        }

        fn connect(
            self: &Arc<Self>,
        ) -> impl Future<Output = std::result::Result<Transport, String>> + Send + 'static {
            let hub = Arc::clone(self);
            async move {
                let action = hub
                    .actions
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("scripted hub had no action queued for dial attempt");
                let (node_end, mut hub_end) = steve_node_wire::testkit::pair();
                let hub_id = hub.hub_id.clone();
                let hub_identity = Arc::clone(&hub.hub_identity);
                let reports = Arc::clone(&hub.reports);
                let rejected = Arc::clone(&hub.rejected);
                let next_gen = hub
                    .generation
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let node_pubkey = hub.node_pubkey;
                let handle = tokio::spawn(async move {
                    if matches!(action, HubAction::MalformedChallenge) {
                        let frame = steve_node_api::upgrade_v1::Frame::ctl(
                            "c",
                            steve_node_api::upgrade_v1::CHALLENGE,
                            0,
                            serde_json::json!({ "unexpected": true }),
                        );
                        let _ = hub_end
                            .send_frame(steve_node_wire::Frame::Text(frame.encode().unwrap()))
                            .await;
                        return;
                    }
                    let (allow_key, admit_result, proto, close_after) = match action {
                        HubAction::FailAdmit(msg) => {
                            (true, Err(msg.to_string()), steve_node_api::PROTOCOL, None)
                        }
                        HubAction::MalformedChallenge => unreachable!(),
                        HubAction::AcceptReport => (
                            true,
                            Err("unexpected hello on AcceptReport".to_string()),
                            steve_node_api::PROTOCOL,
                            None,
                        ),
                        HubAction::RejectReport => (
                            false,
                            Err("unexpected hello on RejectReport".to_string()),
                            steve_node_api::PROTOCOL,
                            None,
                        ),
                        HubAction::Link { proto, close_code } => (
                            true,
                            Ok(Some(handshake::Admitted {
                                generation: next_gen,
                            })),
                            proto,
                            Some(close_code),
                        ),
                    };
                    let admission = MockAdmission {
                        node_pubkey,
                        allow_key,
                        admit_result,
                    };
                    let res = handshake::accept_version(
                        &mut hub_end.sink,
                        &mut hub_end.stream,
                        &hub_id,
                        &admission,
                        Some(&hub_identity),
                        &[],
                        proto,
                    )
                    .await;
                    match (res, close_after) {
                        (Ok((_hello, admitted)), Some(close_code)) => {
                            let mode = steve_node_api::upgrade_v1::Mode::between(
                                steve_node_api::PROTOCOL,
                                proto,
                            );
                            let hub_conn = Conn::spawn(
                                hub_end.sink,
                                hub_end.stream,
                                admitted.generation,
                                Arc::new(NoopHandler),
                                ConnOptions {
                                    mode,
                                    ..Default::default()
                                },
                            );
                            hub_conn.close(None, close_code, "test-close");
                            let _ = hub_conn.closed().await;
                        }
                        (Err(refused), None) if refused.code == handshake::REPORTED => {
                            reports.lock().unwrap().push(refused.detail);
                        }
                        (Err(refused), None) if refused.code == handshake::DENIED && !allow_key => {
                            rejected.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                        (Err(refused), None) if refused.code == handshake::INTERNAL => {}
                        (other, close) => {
                            panic!("unexpected hub handshake outcome (close={close:?}): {other:?}");
                        }
                    }
                });
                hub.handles.lock().unwrap().push(handle);
                Ok((node_end.sink, node_end.stream))
            }
        }

        fn reports(&self) -> Vec<String> {
            self.reports.lock().unwrap().clone()
        }

        fn rejected_count(&self) -> usize {
            self.rejected.load(std::sync::atomic::Ordering::SeqCst)
        }

        async fn finish(&self) {
            let handles = std::mem::take(&mut *self.handles.lock().unwrap());
            for handle in handles {
                handle.await.unwrap();
            }
            assert!(
                self.actions.lock().unwrap().is_empty(),
                "scripted hub had unused actions remaining"
            );
        }
    }

    struct TestNode {
        dir: tempfile::TempDir,
        node: LocalNode,
        server: Arc<NodeServer<LocalNode>>,
        link: Arc<HubLink>,
        node_id: NodeId,
        pairing: Pairing,
        id: Identity,
        status: LinkStatus,
    }

    impl TestNode {
        fn open(hub_id: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let home = Home(dir.path().into());
            let node_id = NodeId::new("dial-test-node").unwrap();
            let node = LocalNode::open(home.node_config(node_id.clone()).unwrap()).unwrap();
            let id = Identity::generate().unwrap();
            let pairing = Pairing {
                hub_url: "http://127.0.0.1:7777".into(),
                node_id: node_id.to_string(),
                hub_id: hub_id.into(),
                pin: None,
                loopback: true,
                hub_key: None,
                name: "dial-test".into(),
            };
            let status = LinkStatus(Some(dir.path().join(LINK_STATUS)));
            let server = NodeServer::new(Arc::new(node.clone()));
            let link = HubLink::new();
            Self {
                dir,
                node,
                server,
                link,
                node_id,
                pairing,
                id,
                status,
            }
        }

        fn dial_loop(&self) -> DialLoop<'_> {
            DialLoop {
                node: &self.node,
                server: &self.server,
                link: &self.link,
                node_id: &self.node_id,
                pairing: &self.pairing,
                id: &self.id,
                home: None,
                status: &self.status,
                known: std::sync::Mutex::new(None),
                pins_now: std::sync::Mutex::new(None),
                trust_now: std::sync::Mutex::new(Trust::LoopbackPlaintext),
                told: ToldFault::default(),
                backoff: INITIAL_BACKOFF,
            }
        }

        fn status_path(&self) -> &Path {
            self.dir.path()
        }
    }

    #[tokio::test]
    async fn successful_link_forgets_reported_fault_within_retell() {
        const HUB_ID: &str = "hub-forget-retell";
        const STEP_SECS: Duration = Duration::from_secs(10);
        const ONE_SECOND: Duration = Duration::from_secs(1);

        // Non-initial delay used to confirm a successful link resets backoff to INITIAL_BACKOFF.
        const ELEVATED_BACKOFF: Duration = Duration::from_secs(8);

        let harness = TestNode::open(HUB_ID);
        let hub = ScriptedHub::new(
            HUB_ID,
            harness.id.public(),
            vec![
                HubAction::FailAdmit("store down"),
                HubAction::AcceptReport,
                HubAction::FailAdmit("store down"),
                HubAction::Link {
                    proto: steve_node_api::PROTOCOL,
                    close_code: close::GOODBYE,
                },
                HubAction::FailAdmit("store down"),
                HubAction::AcceptReport,
                HubAction::FailAdmit("store down"),
                HubAction::FailAdmit("store down"),
                HubAction::AcceptReport,
            ],
        );
        let clock = FakeClock::new(std::time::Instant::now());
        let now = || clock.now();
        let connect = |_, _| hub.connect();
        let mut dial = harness.dial_loop();
        dial.backoff = ELEVATED_BACKOFF;

        dial.step(Ok(harness.pairing.hub_url.clone()), &now, &connect)
            .await
            .unwrap();
        assert_eq!(hub.reports().len(), 1);
        assert!(link_status(harness.status_path()).is_some());

        clock.advance(STEP_SECS);
        dial.step(Ok(harness.pairing.hub_url.clone()), &now, &connect)
            .await
            .unwrap();
        assert_eq!(
            hub.reports().len(),
            1,
            "same fault within RETELL before recovery must stay suppressed"
        );

        clock.advance(STEP_SECS);
        dial.step(Ok(harness.pairing.hub_url.clone()), &now, &connect)
            .await
            .unwrap();
        assert_eq!(link_status(harness.status_path()), None);
        assert_eq!(dial.backoff, INITIAL_BACKOFF);

        clock.advance(STEP_SECS);
        dial.step(Ok(harness.pairing.hub_url.clone()), &now, &connect)
            .await
            .unwrap();
        let reports = hub.reports();
        assert_eq!(
            reports.len(),
            2,
            "same fault after a successful link must be reported again within RETELL"
        );
        assert_eq!(reports[1], reports[0]);

        clock.advance(RETELL - ONE_SECOND);
        dial.step(Ok(harness.pairing.hub_url.clone()), &now, &connect)
            .await
            .unwrap();
        assert_eq!(
            hub.reports().len(),
            2,
            "same fault within RETELL of the post-link report must stay suppressed"
        );

        clock.advance(ONE_SECOND);
        dial.step(Ok(harness.pairing.hub_url.clone()), &now, &connect)
            .await
            .unwrap();
        assert_eq!(hub.reports().len(), 3);

        hub.finish().await;
        harness.node.shutdown().await;
    }

    #[tokio::test]
    async fn unacknowledged_report_is_not_remembered() {
        const HUB_ID: &str = "hub-unack";
        const SHORT_STEP: Duration = Duration::from_secs(5);

        let harness = TestNode::open(HUB_ID);
        let hub = ScriptedHub::new(
            HUB_ID,
            harness.id.public(),
            vec![
                HubAction::FailAdmit("store down"),
                HubAction::RejectReport,
                HubAction::FailAdmit("store down"),
                HubAction::AcceptReport,
                HubAction::FailAdmit("store down"),
            ],
        );
        let clock = FakeClock::new(std::time::Instant::now());
        let now = || clock.now();
        let connect = |_, _| hub.connect();
        let mut dial = harness.dial_loop();

        dial.step(Ok(harness.pairing.hub_url.clone()), &now, &connect)
            .await
            .unwrap();
        assert_eq!(hub.rejected_count(), 1);
        assert!(
            hub.reports().is_empty(),
            "discarded report without NOTED must not be remembered"
        );

        clock.advance(SHORT_STEP);
        dial.step(Ok(harness.pairing.hub_url.clone()), &now, &connect)
            .await
            .unwrap();
        assert_eq!(
            hub.reports().len(),
            1,
            "next failure retries reporting because the previous report was not noted"
        );

        clock.advance(SHORT_STEP);
        dial.step(Ok(harness.pairing.hub_url.clone()), &now, &connect)
            .await
            .unwrap();
        assert_eq!(hub.reports().len(), 1);

        hub.finish().await;
        harness.node.shutdown().await;
    }

    #[tokio::test]
    async fn link_closed_with_denied_and_upgrade_mode_both_forget_told() {
        const HUB_ID: &str = "hub-denied-upgrade";
        const STEP_SECS: Duration = Duration::from_secs(10);

        let harness = TestNode::open(HUB_ID);
        let hub = ScriptedHub::new(
            HUB_ID,
            harness.id.public(),
            vec![
                HubAction::FailAdmit("store down"),
                HubAction::AcceptReport,
                HubAction::Link {
                    proto: steve_node_api::PROTOCOL,
                    close_code: close::DENIED,
                },
                HubAction::FailAdmit("store down"),
                HubAction::AcceptReport,
                HubAction::Link {
                    proto: steve_node_api::PROTOCOL + 1,
                    close_code: close::GOODBYE,
                },
                HubAction::FailAdmit("store down"),
                HubAction::AcceptReport,
            ],
        );
        let clock = FakeClock::new(std::time::Instant::now());
        let now = || clock.now();
        let connect = |_, _| hub.connect();
        let mut dial = harness.dial_loop();

        dial.step(Ok(harness.pairing.hub_url.clone()), &now, &connect)
            .await
            .unwrap();
        assert_eq!(hub.reports().len(), 1);
        assert!(link_status(harness.status_path()).is_some());

        clock.advance(STEP_SECS);
        dial.step(Ok(harness.pairing.hub_url.clone()), &now, &connect)
            .await
            .unwrap();
        assert!(
            link_status(harness.status_path()).is_some(),
            "post-handshake DENIED sets retry failure status while still clearing told"
        );

        clock.advance(STEP_SECS);
        dial.step(Ok(harness.pairing.hub_url.clone()), &now, &connect)
            .await
            .unwrap();
        assert_eq!(hub.reports().len(), 2);

        clock.advance(STEP_SECS);
        dial.step(Ok(harness.pairing.hub_url.clone()), &now, &connect)
            .await
            .unwrap();
        assert!(
            link_status(harness.status_path()).is_some(),
            "Mode::Upgrade must preserve link_status until a Mode::Normal link proves healthy"
        );

        clock.advance(STEP_SECS);
        dial.step(Ok(harness.pairing.hub_url.clone()), &now, &connect)
            .await
            .unwrap();
        assert_eq!(
            hub.reports().len(),
            3,
            "Mode::Upgrade link must still clear told because the Hub clears failures when installing any link"
        );

        hub.finish().await;
        harness.node.shutdown().await;
    }

    #[tokio::test]
    async fn told_keeps_prior_fault_when_new_report_is_rejected() {
        const HUB_ID: &str = "hub-keep-prior-fault";
        const STEP_SECS: Duration = Duration::from_secs(10);
        const INTERNAL_FAULT: &str = "internal: the hub could not decide; dial again";
        const MALFORMED_FAULT: &str = "invalid: malformed challenge";

        let harness = TestNode::open(HUB_ID);
        let hub = ScriptedHub::new(
            HUB_ID,
            harness.id.public(),
            vec![
                HubAction::FailAdmit("store down"),
                HubAction::AcceptReport,
                HubAction::MalformedChallenge,
                HubAction::RejectReport,
                HubAction::FailAdmit("store down"),
                HubAction::MalformedChallenge,
                HubAction::AcceptReport,
            ],
        );
        let clock = FakeClock::new(std::time::Instant::now());
        let now = || clock.now();
        let connect = |_, _| hub.connect();
        let mut dial = harness.dial_loop();

        // 1. Internal fault is reported and acknowledged (`noted`), entering RETELL suppression.
        dial.step(Ok(harness.pairing.hub_url.clone()), &now, &connect)
            .await
            .unwrap();
        assert_eq!(hub.reports(), vec![INTERNAL_FAULT]);
        assert_eq!(hub.rejected_count(), 0);

        // 2. A distinct handshake fault triggers a report that is rejected (`DENIED`).
        clock.advance(STEP_SECS);
        dial.step(Ok(harness.pairing.hub_url.clone()), &now, &connect)
            .await
            .unwrap();
        assert_eq!(hub.rejected_count(), 1);
        assert_eq!(hub.reports(), vec![INTERNAL_FAULT]);

        // 3. The prior internal fault within RETELL stays suppressed because step 2 did not overwrite `told`.
        clock.advance(STEP_SECS);
        dial.step(Ok(harness.pairing.hub_url.clone()), &now, &connect)
            .await
            .unwrap();
        assert_eq!(hub.rejected_count(), 1);
        assert_eq!(hub.reports(), vec![INTERNAL_FAULT]);

        // 4. Retrying the second fault still reports immediately because the rejected report was not remembered.
        clock.advance(STEP_SECS);
        dial.step(Ok(harness.pairing.hub_url.clone()), &now, &connect)
            .await
            .unwrap();
        assert_eq!(hub.reports(), vec![INTERNAL_FAULT, MALFORMED_FAULT]);

        hub.finish().await;
        harness.node.shutdown().await;
    }

    #[test]
    fn serve_future_is_send() {
        fn assert_future_send<F: std::future::Future + Send>(_f: F) {}
        fn assert_serve_send(node: LocalNode, p: &Pairing, id: &Identity, trust: &Trust) {
            assert_future_send(serve(node, p, id, trust));
        }
        let _: fn(LocalNode, &Pairing, &Identity, &Trust) = assert_serve_send;
    }
}
