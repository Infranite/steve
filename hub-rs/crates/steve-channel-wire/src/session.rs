//! Unified client [`WireChannelDriver`] over Unix Domain Socket NDJSON, remote WSS, or generic
//! async byte streams.
//!
//! Shares ONE single reader/writer/handshake/keepalive state machine across both NDJSON and
//! WebSocket transports:
//! - Periodic `ping` loop (`WireTiming.ping`) + `silence` timeout enforced on BOTH transports.
//! - Fail-closed transport shutdown (`1003` / `1008`) on malformed `changes.batch`, invalid
//!   envelope timestamps, or subscription backpressure window overflow (zero silent drops).
//! - Stale-subscription filtering so old in-flight batches never leak across resubscribes.
//! - Live `ChannelHello` cache updated on `CapabilitiesChanged` and `AuthStateChanged`.
//! - Cached `steve_plugin_*` boundary metrics bound to a Hub-trusted plugin label.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use steve_channel_api::{
    AckBatchReq, CHANNEL_PROTOCOL_VERSION, CapabilityGapReason, CapabilityKey, ChannelCapabilities,
    ChannelDriver, ChannelError, ChannelErrorCode, ChannelHello, ChannelLimits, CloseTurnReq,
    ConfigureCapabilitiesReq, DeleteMessageReq, DepartmentListPage, DepartmentListReq,
    DepartmentMembersReq, DirectoryLookupReq, DirectoryLookupRes, DirectorySearchReq,
    DirectorySelfContext, DisconnectReq, DisconnectRes, DriverHealth, DriverMetricsSnapshot,
    EditMessageReq, EditReceipt, ErrorScope, ExpandForwardReq, ForwardedBundle, GetMessagesReq,
    HistoryPage, HistoryReq, InboundBatch, InboundEvent, InteractionAck, InteractionId,
    MAX_DIRECT_REPORTS_SEED, MAX_FRAME_BYTES_CEILING, MAX_REPORTING_CHAIN_HOPS, MarkReadReq,
    MediaDownloadReq, MediaPayload, MediaUploadReq, MediaUploadRes, MemberListPage, MemberListReq,
    MessageCreatedEvent, MessageReceipt, OpenDirectSpaceReq, OpenTurnReq, OrgPersonPage,
    ProactiveNotifyReq, ProfileCallReq, ProfileCallRes, ProfileLookupReq, ProfileLookupRes,
    PromptApprovalReq, PromptHumanInputReq, ReactionReceipt, ReactionReq, RemoteSpaceId,
    RetryDirective, SearchReq, SendMessageReq, SettleApprovalReq, SettleHumanInputReq,
    SpaceListPage, SpaceListReq, SpaceMetadata, SubscribeReq, SubscribeRes, SubscriptionId,
    TenantKind, ThreadHistoryReq, TimestampMs, TurnEventReq, TurnHandle, TurnReceipt, TypingReq,
};
use steve_node_wire::tls;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error as WsError, Message as WsMessage};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::codec::{
    self, EmptyParams, EmptyRes, GetMessagesRes, HelloParams, IncomingFrame, InteractionAckParams,
    METHOD_CAPABILITIES_CONFIGURE, METHOD_CHANGES_ACK, METHOD_CHANGES_BATCH,
    METHOD_CHANGES_SUBSCRIBE, METHOD_DIRECTORY_DEPARTMENT_MEMBERS,
    METHOD_DIRECTORY_DEPARTMENTS_LIST, METHOD_DIRECTORY_PEOPLE_LOOKUP,
    METHOD_DIRECTORY_PEOPLE_SEARCH, METHOD_DIRECTORY_SELF_CONTEXT, METHOD_HEALTH_GET, METHOD_HELLO,
    METHOD_INTERACTIONS_ACK, METHOD_MESSAGES_DELETE, METHOD_MESSAGES_EDIT,
    METHOD_MESSAGES_EXPAND_FORWARD, METHOD_MESSAGES_GET, METHOD_MESSAGES_HISTORY,
    METHOD_MESSAGES_MARK_READ, METHOD_MESSAGES_SEARCH, METHOD_MESSAGES_SEND, METHOD_METRICS_REPORT,
    METHOD_PEOPLE_LOOKUP, METHOD_PING, METHOD_PROFILE_CALL, METHOD_REACTIONS_MUTATE,
    METHOD_SESSION_DISCONNECT, METHOD_SIGNALS_TYPING, METHOD_SPACES_GET, METHOD_SPACES_LIST,
    METHOD_SPACES_MEMBERS, METHOD_SPACES_OPEN_DIRECT, METHOD_THREADS_HISTORY, METHOD_TURNS_CLOSE,
    METHOD_TURNS_EVENT, METHOD_TURNS_NOTIFY, METHOD_TURNS_OPEN, METHOD_TURNS_PROMPT_APPROVAL,
    METHOD_TURNS_PROMPT_INPUT, METHOD_TURNS_SETTLE_APPROVAL, METHOD_TURNS_SETTLE_INPUT, PingRes,
    SpaceGetParams,
};
use crate::endpoint::{EndpointRefusal, WsEndpoint, is_valid_bearer_token};
use crate::media::{self, connection_closed_error, read_bounded_line, timeout_error};
use crate::meters::PluginSessionMeters;
use crate::transport::ChannelTransport;

/// Default Hub version string reported during wire handshake.
pub const HUB_WIRE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Bounded outgoing frame queue capacity on a wire session.
const OUTBOUND_FRAME_QUEUE_CAP: usize = 64;

/// Default trusted plugin metric label when callers do not pass an explicit Hub-owned label.
const DEFAULT_PLUGIN_METRIC_LABEL: &str = "channel_v2";

/// WebSocket close code: endpoint going away / silence timeout.
const WS_CLOSE_GOING_AWAY: u16 = 1001;
/// WebSocket close code: protocol / decode violation.
const WS_CLOSE_PROTOCOL_ERROR: u16 = 1003;
/// WebSocket close code: policy violation (backpressure window overflow).
const WS_CLOSE_POLICY_VIOLATION: u16 = 1008;
/// WebSocket close code: frame exceeds hard byte cap.
const WS_CLOSE_TOO_LARGE: u16 = 1009;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Protocol timeout configuration (`protocol.rs` §3.1, §9.1).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct WireTiming {
    pub hello: Duration,
    pub call: Duration,
    pub history: Duration,
    pub media: Duration,
    pub ping: Duration,
    pub silence: Duration,
}

impl Default for WireTiming {
    fn default() -> Self {
        Self {
            hello: Duration::from_secs(10),
            call: Duration::from_secs(30),
            history: Duration::from_secs(60),
            media: Duration::from_secs(120),
            ping: Duration::from_secs(20),
            silence: Duration::from_secs(60),
        }
    }
}

/// Out-of-band media channel paired with a [`WireChannelDriver`].
#[derive(Clone)]
pub enum MediaChannel {
    /// Local Unix socket `SMV2` binary media side-channel (same socket path as NDJSON control).
    #[cfg(unix)]
    UnixSocket { path: PathBuf },
    /// Remote same-origin HTTP `/v2/media` with Bearer token, pinned TLS, and zero redirects.
    Http {
        endpoint: WsEndpoint,
        token: Zeroizing<String>,
        client: reqwest::Client,
    },
    /// In-process delegate used for hermetic duplex-stream tests.
    InProcess(Arc<dyn ChannelDriver>),
    /// No media transport configured (media calls fail with `CapabilityUnsupported`).
    Disabled,
}

enum OutFrame {
    Text(String),
    Close { code: u16, reason: &'static str },
}

enum InFrame {
    Text(String),
    Closed(String),
    TooLarge,
    BinaryFrame,
}

type PendingResult = Result<Box<RawValue>, ChannelError>;
type PendingMap = HashMap<u64, oneshot::Sender<PendingResult>>;

enum ActiveSubState {
    Pending(mpsc::Sender<InboundBatch>),
    Bound(SubscriptionId, mpsc::Sender<InboundBatch>),
}

#[derive(Default)]
struct SubTracker {
    active: Option<ActiveSubState>,
    superseded: HashSet<SubscriptionId>,
}

struct WireSession {
    hello: Arc<RwLock<ChannelHello>>,
    initial_hello: ChannelHello,
    limits: ChannelLimits,
    timing: WireTiming,
    out_tx: mpsc::Sender<OutFrame>,
    pending: Arc<Mutex<PendingMap>>,
    inflight: Arc<Semaphore>,
    next_id: AtomicU64,
    subs: Arc<Mutex<SubTracker>>,
    latest_metrics: Arc<Mutex<DriverMetricsSnapshot>>,
    meters: Arc<PluginSessionMeters>,
    closed: CancellationToken,
    close_reason: Arc<Mutex<Option<String>>>,
    media: MediaChannel,
}

/// Wire-backed [`ChannelDriver`] talking `channel.v2` over Unix Socket NDJSON, remote WSS, or an
/// async duplex stream.
#[derive(Clone)]
pub struct WireChannelDriver {
    session: Arc<WireSession>,
}

impl WireChannelDriver {
    /// Connects to a validated [`ChannelTransport`] (either a local Hub-supervised Unix socket
    /// or a remote/loopback WebSocket endpoint), completes the mandatory `channel.v2` `hello`,
    /// starts periodic `ping` + `silence` monitoring, and binds `steve_plugin_*` meters to the
    /// Hub-trusted `plugin_label`.
    pub async fn connect(
        transport: &ChannelTransport,
        plugin_label: impl Into<metrics::SharedString>,
        timing: WireTiming,
    ) -> Result<Self, ChannelError> {
        Self::connect_with_capabilities(transport, plugin_label, Vec::new(), timing).await
    }

    /// Connects to a validated [`ChannelTransport`] and advertises Hub-enabled capability domains
    /// directly in the initial `hello` handshake.
    pub async fn connect_with_capabilities(
        transport: &ChannelTransport,
        plugin_label: impl Into<metrics::SharedString>,
        enabled_capabilities: Vec<CapabilityKey>,
        timing: WireTiming,
    ) -> Result<Self, ChannelError> {
        match transport {
            #[cfg(unix)]
            ChannelTransport::UnixSocket { path } => {
                Self::connect_unix_labeled_with_caps(
                    path.clone(),
                    plugin_label,
                    enabled_capabilities,
                    timing,
                )
                .await
            }
            ChannelTransport::WebSocket { endpoint, token } => {
                Self::connect_ws_endpoint_labeled_with_caps(
                    endpoint.clone(),
                    token.as_str(),
                    plugin_label,
                    enabled_capabilities,
                    timing,
                )
                .await
            }
        }
    }

    /// One-shot handshake readiness probe for plugin connect/upgrade verification: dials
    /// `transport`, verifies `protocol_version == 2` and a valid [`ChannelHello`], closes the
    /// probe session cleanly, and returns the negotiated [`ChannelHello`].
    pub async fn probe_hello(
        transport: &ChannelTransport,
        plugin_label: impl Into<metrics::SharedString>,
        timing: WireTiming,
    ) -> Result<ChannelHello, ChannelError> {
        let driver = Self::connect(transport, plugin_label, timing).await?;
        let hello = driver.hello().await?;
        driver.close();
        Ok(hello)
    }

    /// Connects to a local managed `channel.v2` plugin over a Unix Domain Socket (NDJSON control
    /// stream + `SMV2` binary media over the same socket) and performs the mandatory `hello`.
    #[cfg(unix)]
    pub async fn connect_unix(
        path: impl Into<PathBuf>,
        timing: WireTiming,
    ) -> Result<Self, ChannelError> {
        Self::connect_unix_labeled(path, DEFAULT_PLUGIN_METRIC_LABEL, timing).await
    }

    /// Connects over Unix Domain Socket with an explicit Hub-trusted `plugin_label` for metrics.
    #[cfg(unix)]
    pub async fn connect_unix_labeled(
        path: impl Into<PathBuf>,
        plugin_label: impl Into<metrics::SharedString>,
        timing: WireTiming,
    ) -> Result<Self, ChannelError> {
        Self::connect_unix_labeled_with_caps(path, plugin_label, Vec::new(), timing).await
    }

    #[cfg(unix)]
    async fn connect_unix_labeled_with_caps(
        path: impl Into<PathBuf>,
        plugin_label: impl Into<metrics::SharedString>,
        enabled_capabilities: Vec<CapabilityKey>,
        timing: WireTiming,
    ) -> Result<Self, ChannelError> {
        let path = path.into();
        let stream = tokio::time::timeout(timing.hello, tokio::net::UnixStream::connect(&path))
            .await
            .map_err(|_| timeout_error(ErrorScope::Connection))?
            .map_err(|_| connection_closed_error())?;
        let (out_tx, in_rx) = spawn_ndjson_io(stream);
        Self::start_session(
            out_tx,
            in_rx,
            MediaChannel::UnixSocket { path },
            plugin_label.into(),
            enabled_capabilities,
            timing,
        )
        .await
    }

    /// Connects to a remote self-hosted `channel.v2` gateway over WebSocket (`wss://` or literal
    /// loopback `ws://`) with `Authorization: Bearer <token>`, leaf-pin-aware HTTP media client,
    /// and mandatory `hello`.
    pub async fn connect_ws(
        url: &str,
        token: &str,
        pin: Option<&str>,
        timing: WireTiming,
    ) -> Result<Self, ChannelError> {
        Self::connect_ws_labeled(url, token, pin, DEFAULT_PLUGIN_METRIC_LABEL, timing).await
    }

    /// Connects over WebSocket with an explicit Hub-trusted `plugin_label` for metrics.
    pub async fn connect_ws_labeled(
        url: &str,
        token: &str,
        pin: Option<&str>,
        plugin_label: impl Into<metrics::SharedString>,
        timing: WireTiming,
    ) -> Result<Self, ChannelError> {
        if !is_valid_bearer_token(token) {
            return Err(ChannelError::invalid_field(
                "token",
                EndpointRefusal::Token.code(),
            ));
        }
        let ep = WsEndpoint::parse(url, pin)
            .map_err(|r| ChannelError::invalid_field("url", r.code()))?;
        ep.check_host_guard()
            .map_err(|r| ChannelError::invalid_field("url", r.code()))?;
        Self::connect_ws_endpoint_labeled(ep, token, plugin_label, timing).await
    }

    async fn connect_ws_endpoint_labeled(
        ep: WsEndpoint,
        token: &str,
        plugin_label: impl Into<metrics::SharedString>,
        timing: WireTiming,
    ) -> Result<Self, ChannelError> {
        Self::connect_ws_endpoint_labeled_with_caps(ep, token, plugin_label, Vec::new(), timing)
            .await
    }

    async fn connect_ws_endpoint_labeled_with_caps(
        ep: WsEndpoint,
        token: &str,
        plugin_label: impl Into<metrics::SharedString>,
        enabled_capabilities: Vec<CapabilityKey>,
        timing: WireTiming,
    ) -> Result<Self, ChannelError> {
        let ws = dial_ws(&ep, token, timing).await?;
        let http_client = ep.build_http_client(timing.media)?;
        let media = MediaChannel::Http {
            endpoint: ep,
            token: Zeroizing::new(token.to_owned()),
            client: http_client,
        };
        let (out_tx, in_rx) = spawn_ws_io(ws);
        Self::start_session(
            out_tx,
            in_rx,
            media,
            plugin_label.into(),
            enabled_capabilities,
            timing,
        )
        .await
    }

    /// Connects over any async byte stream carrying NDJSON JSON-RPC 2.0 (e.g. `DuplexStream` or
    /// `UnixStream::pair`) and performs the mandatory `hello`.
    pub async fn connect_ndjson_stream<S>(
        io: S,
        media: MediaChannel,
        timing: WireTiming,
    ) -> Result<Self, ChannelError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Self::connect_ndjson_labeled(io, media, DEFAULT_PLUGIN_METRIC_LABEL, timing).await
    }

    /// Connects over an async byte stream with an explicit Hub-trusted `plugin_label` for metrics.
    pub async fn connect_ndjson_labeled<S>(
        io: S,
        media: MediaChannel,
        plugin_label: impl Into<metrics::SharedString>,
        timing: WireTiming,
    ) -> Result<Self, ChannelError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (out_tx, in_rx) = spawn_ndjson_io(io);
        Self::start_session(
            out_tx,
            in_rx,
            media,
            plugin_label.into(),
            Vec::new(),
            timing,
        )
        .await
    }

    async fn start_session(
        out_tx: mpsc::Sender<OutFrame>,
        mut in_rx: mpsc::Receiver<InFrame>,
        media: MediaChannel,
        plugin_label: metrics::SharedString,
        enabled_capabilities: Vec<CapabilityKey>,
        timing: WireTiming,
    ) -> Result<Self, ChannelError> {
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let subs: Arc<Mutex<SubTracker>> = Arc::new(Mutex::new(SubTracker::default()));
        let latest_metrics: Arc<Mutex<DriverMetricsSnapshot>> =
            Arc::new(Mutex::new(DriverMetricsSnapshot::default()));
        let meters = Arc::new(PluginSessionMeters::new(plugin_label));
        let closed = CancellationToken::new();
        let close_reason: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        // Phase 1: bootstrap reader while handshake completes (no live hello yet).
        let live_hello_slot: Arc<Mutex<Option<Arc<RwLock<ChannelHello>>>>> =
            Arc::new(Mutex::new(None));
        let max_frame_slot: Arc<AtomicU64> =
            Arc::new(AtomicU64::new(MAX_FRAME_BYTES_CEILING as u64));

        let pending_r = pending.clone();
        let subs_r = subs.clone();
        let latest_metrics_r = latest_metrics.clone();
        let meters_r = meters.clone();
        let out_tx_r = out_tx.clone();
        let closed_r = closed.clone();
        let close_reason_r = close_reason.clone();
        let live_hello_r = live_hello_slot.clone();
        let max_frame_r = max_frame_slot.clone();
        let silence = timing.silence;

        tokio::spawn(async move {
            loop {
                let next = tokio::select! {
                    _ = closed_r.cancelled() => break,
                    r = tokio::time::timeout(silence, in_rx.recv()) => r,
                };
                match next {
                    Err(_) => {
                        close_session(
                            &out_tx_r,
                            &closed_r,
                            &close_reason_r,
                            WS_CLOSE_GOING_AWAY,
                            "silence timeout",
                        );
                        break;
                    }
                    Ok(None) => {
                        close_session(
                            &out_tx_r,
                            &closed_r,
                            &close_reason_r,
                            WS_CLOSE_GOING_AWAY,
                            "transport closed",
                        );
                        break;
                    }
                    Ok(Some(InFrame::Closed(why))) => {
                        lock(&close_reason_r).get_or_insert(why);
                        closed_r.cancel();
                        break;
                    }
                    Ok(Some(InFrame::TooLarge)) => {
                        close_session(
                            &out_tx_r,
                            &closed_r,
                            &close_reason_r,
                            WS_CLOSE_TOO_LARGE,
                            "frame over cap",
                        );
                        break;
                    }
                    Ok(Some(InFrame::BinaryFrame)) => {
                        close_session(
                            &out_tx_r,
                            &closed_r,
                            &close_reason_r,
                            WS_CLOSE_PROTOCOL_ERROR,
                            "binary frame",
                        );
                        break;
                    }
                    Ok(Some(InFrame::Text(line))) => {
                        let max_bytes = max_frame_r.load(Ordering::Relaxed) as usize;
                        if let Err((code, why)) = handle_incoming_text(
                            &line,
                            max_bytes,
                            &pending_r,
                            &subs_r,
                            &live_hello_r,
                            &latest_metrics_r,
                            &meters_r,
                            &out_tx_r,
                        ) {
                            close_session(&out_tx_r, &closed_r, &close_reason_r, code, why);
                            break;
                        }
                    }
                }
            }
            lock(&pending_r).clear();
            lock(&subs_r).active = None;
            meters_r.set_inbound_backlog(0);
            closed_r.cancel();
        });

        // Phase 2: mandatory `hello` handshake.
        let params = HelloParams {
            protocol_version: CHANNEL_PROTOCOL_VERSION,
            hub_version: HUB_WIRE_VERSION.to_owned(),
            time_ms: TimestampMs::now_utc(),
            enabled_capabilities,
        };
        let hello: ChannelHello = send_rpc_raw(
            &meters,
            &out_tx,
            &pending,
            &closed,
            1,
            METHOD_HELLO,
            &params,
            MAX_FRAME_BYTES_CEILING,
            timing.hello,
        )
        .await?;
        if let Err(err) = hello.validate() {
            close_session(
                &out_tx,
                &closed,
                &close_reason,
                WS_CLOSE_PROTOCOL_ERROR,
                "invalid hello",
            );
            return Err(err);
        }
        let limits = hello.limits.clamped_to_ceiling();
        max_frame_slot.store(limits.max_frame_bytes as u64, Ordering::Relaxed);
        let live_hello = Arc::new(RwLock::new(hello.clone()));
        *lock(&live_hello_slot) = Some(live_hello.clone());

        let inflight = Arc::new(Semaphore::new(limits.max_inflight_requests));
        let session = Arc::new(WireSession {
            hello: live_hello,
            initial_hello: hello,
            limits,
            timing,
            out_tx,
            pending,
            inflight,
            next_id: AtomicU64::new(2),
            subs,
            latest_metrics,
            meters,
            closed: closed.clone(),
            close_reason,
            media,
        });

        // Phase 3: spawn periodic ping keepalive so idle connections never hit silence timeout.
        if !timing.ping.is_zero() {
            let weak = Arc::downgrade(&session);
            let ping_every = timing.ping;
            tokio::spawn(async move {
                ping_loop(weak, ping_every, closed).await;
            });
        }

        Ok(Self { session })
    }

    /// Returns the immutable `ChannelHello` captured during the initial handshake.
    pub fn handshake(&self) -> &ChannelHello {
        &self.session.initial_hello
    }

    /// Returns the latest `metrics.report` snapshot received from the remote peer.
    pub fn latest_metrics(&self) -> DriverMetricsSnapshot {
        lock(&self.session.latest_metrics).clone()
    }

    /// True if the underlying wire session has closed or failed.
    pub fn is_closed(&self) -> bool {
        self.session.closed.is_cancelled()
    }

    /// Diagnostic reason why the session closed, if closed.
    pub fn close_reason(&self) -> Option<String> {
        lock(&self.session.close_reason).clone()
    }

    /// Actively closes the wire transport.
    pub fn close(&self) {
        close_session(
            &self.session.out_tx,
            &self.session.closed,
            &self.session.close_reason,
            1000,
            "client closed",
        );
    }

    async fn call<P: Serialize, R: for<'de> Deserialize<'de>>(
        &self,
        method: &'static str,
        params: &P,
        timeout: Duration,
    ) -> Result<R, ChannelError> {
        let _permit = self
            .session
            .inflight
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| connection_closed_error())?;
        let id = self.session.next_id.fetch_add(1, Ordering::Relaxed);
        send_rpc_raw(
            &self.session.meters,
            &self.session.out_tx,
            &self.session.pending,
            &self.session.closed,
            id,
            method,
            params,
            self.session.limits.max_frame_bytes,
            timeout,
        )
        .await
    }
}

async fn ping_loop(session: Weak<WireSession>, every: Duration, closed: CancellationToken) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(every) => {}
            _ = closed.cancelled() => return,
        }
        let Some(sess) = session.upgrade() else {
            return;
        };
        let drv = WireChannelDriver { session: sess };
        let _ = drv.ping().await;
    }
}

fn close_session(
    out_tx: &mpsc::Sender<OutFrame>,
    closed: &CancellationToken,
    close_reason: &Mutex<Option<String>>,
    code: u16,
    reason: &'static str,
) {
    if closed.is_cancelled() {
        return;
    }
    lock(close_reason).get_or_insert_with(|| format!("{code} {reason}"));
    let _ = out_tx.try_send(OutFrame::Close { code, reason });
    closed.cancel();
}

struct PendingGuard<'a> {
    pending: &'a Mutex<PendingMap>,
    id: u64,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        lock(self.pending).remove(&self.id);
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_rpc_raw<P: Serialize, R: for<'de> Deserialize<'de>>(
    meters: &PluginSessionMeters,
    out_tx: &mpsc::Sender<OutFrame>,
    pending: &Mutex<PendingMap>,
    closed: &CancellationToken,
    id: u64,
    method: &'static str,
    params: &P,
    max_frame_bytes: usize,
    timeout: Duration,
) -> Result<R, ChannelError> {
    let started = Instant::now();
    if closed.is_cancelled() {
        meters.record_call(method, "closed", 0.0);
        return Err(connection_closed_error());
    }
    let frame = codec::encode_request(id, method, params, max_frame_bytes)?;
    let (tx, rx) = oneshot::channel();
    lock(pending).insert(id, tx);
    // RAII guard ensures cancelled/dropped RPC futures never leak entries in `pending`.
    let _pending_guard = PendingGuard { pending, id };
    if out_tx.send(OutFrame::Text(frame)).await.is_err() {
        meters.record_call(method, "closed", started.elapsed().as_secs_f64());
        return Err(connection_closed_error());
    }
    let outcome = wait_rpc_response_with(rx, tokio::time::sleep(timeout), closed).await;
    let result_label = match &outcome {
        Ok(_) => "ok",
        Err(e) => e.code.as_code(),
    };
    meters.record_call(method, result_label, started.elapsed().as_secs_f64());
    outcome
}

fn decode_rpc_result<R: for<'de> Deserialize<'de>>(res: PendingResult) -> Result<R, ChannelError> {
    match res {
        Ok(raw) => serde_json::from_str::<R>(raw.get())
            .map_err(|_| ChannelError::invalid_field("result", "decode_failed")),
        Err(err) => Err(err),
    }
}

async fn wait_rpc_response_with<
    R: for<'de> Deserialize<'de>,
    T: std::future::Future<Output = ()>,
>(
    mut rx: oneshot::Receiver<PendingResult>,
    timeout: T,
    closed: &CancellationToken,
) -> Result<R, ChannelError> {
    // An answer delivered before close or timeout wins, even if the reader task sends on `tx` and
    // cancels `closed` between polling `rx` and polling later arms in the same `select!` poll.
    tokio::select! {
        biased;
        res = &mut rx => match res {
            Ok(r) => decode_rpc_result(r),
            Err(_) => Err(connection_closed_error()),
        },
        _ = timeout => match rx.try_recv() {
            Ok(r) => decode_rpc_result(r),
            Err(oneshot::error::TryRecvError::Closed) => Err(connection_closed_error()),
            Err(oneshot::error::TryRecvError::Empty) => Err(timeout_error(ErrorScope::Operation)),
        },
        _ = closed.cancelled() => match rx.try_recv() {
            Ok(r) => decode_rpc_result(r),
            Err(_) => Err(connection_closed_error()),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_incoming_text(
    text: &str,
    max_frame_bytes: usize,
    pending: &Mutex<PendingMap>,
    subs: &Mutex<SubTracker>,
    live_hello: &Mutex<Option<Arc<RwLock<ChannelHello>>>>,
    latest_metrics: &Mutex<DriverMetricsSnapshot>,
    meters: &PluginSessionMeters,
    out_tx: &mpsc::Sender<OutFrame>,
) -> Result<(), (u16, &'static str)> {
    let frame = codec::parse_incoming_frame(text, max_frame_bytes).map_err(|e| match e {
        codec::WireFrameError::FrameTooLarge { .. } => (WS_CLOSE_TOO_LARGE, "frame too large"),
        codec::WireFrameError::MalformedJsonRpc { .. } => {
            (WS_CLOSE_PROTOCOL_ERROR, "malformed json-rpc")
        }
    })?;
    match frame {
        IncomingFrame::Response { id, result } => {
            if let Some(tx) = lock(pending).remove(&id) {
                let _ = tx.send(result);
            }
        }
        IncomingFrame::Request { id, .. } => {
            // `protocol.rs` §1.3: servers MUST NOT issue outbound commands to the Hub.
            let err = ChannelError::capability_unsupported(
                CapabilityKey::Signals,
                CapabilityGapReason::PlatformUnsupported,
            );
            let reply = codec::encode_err_response(id, &err);
            let _ = out_tx.try_send(OutFrame::Text(reply));
        }
        IncomingFrame::Notification { method, params } => {
            if method == METHOD_CHANGES_BATCH {
                let raw = params.as_deref().map_or("{}", RawValue::get);
                let batch: InboundBatch = serde_json::from_str(raw)
                    .map_err(|_| (WS_CLOSE_PROTOCOL_ERROR, "malformed changes.batch"))?;
                let now = TimestampMs::now_utc();
                for env in &batch.events {
                    if !env.occurred_at.is_in_bounds(now) || !env.received_at.is_in_bounds(now) {
                        return Err((WS_CLOSE_PROTOCOL_ERROR, "timestamp out of bounds"));
                    }
                    // Keep cached live `ChannelHello` synchronized on dynamic updates (S1).
                    if let Some(h_lock) = lock(live_hello).as_ref() {
                        match &env.payload {
                            InboundEvent::CapabilitiesChanged(caps) => {
                                if let Ok(mut h) = h_lock.write() {
                                    h.capabilities = caps.clone();
                                }
                            }
                            InboundEvent::AuthStateChanged(ev) => {
                                if let Ok(mut h) = h_lock.write() {
                                    h.auth_state = ev.auth_state;
                                    h.write_policy = ev.write_policy;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                let mut tracker = lock(subs);
                if tracker.superseded.contains(&batch.subscription) {
                    return Ok(());
                }
                let maybe_tx = match &tracker.active {
                    Some(ActiveSubState::Bound(id, tx)) if *id == batch.subscription => Some(tx),
                    Some(ActiveSubState::Pending(tx)) => Some(tx),
                    _ => None,
                };
                if let Some(tx) = maybe_tx {
                    let queued = tx.max_capacity().saturating_sub(tx.capacity());
                    meters.set_inbound_backlog(queued + 1);
                    match tx.try_send(batch) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            return Err((
                                WS_CLOSE_POLICY_VIOLATION,
                                "more unacknowledged batches than window",
                            ));
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            tracker.active = None;
                            meters.set_inbound_backlog(0);
                        }
                    }
                }
            } else if method == METHOD_METRICS_REPORT {
                let raw = params.as_deref().map_or("{}", RawValue::get);
                if let Ok(snap) = serde_json::from_str::<DriverMetricsSnapshot>(raw) {
                    meters.record_forwarded(&snap);
                    *lock(latest_metrics) = snap;
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Transport I/O adapters (NDJSON stream & WebSocket -> unified `OutFrame` / `InFrame`).

fn spawn_ndjson_io<S>(io: S) -> (mpsc::Sender<OutFrame>, mpsc::Receiver<InFrame>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (read_half, mut write_half) = tokio::io::split(io);
    let (out_tx, mut out_rx) = mpsc::channel::<OutFrame>(OUTBOUND_FRAME_QUEUE_CAP);
    let (in_tx, in_rx) = mpsc::channel::<InFrame>(OUTBOUND_FRAME_QUEUE_CAP);

    tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            match frame {
                OutFrame::Text(line) => {
                    if write_half.write_all(line.as_bytes()).await.is_err()
                        || write_half.write_all(b"\n").await.is_err()
                        || write_half.flush().await.is_err()
                    {
                        break;
                    }
                }
                OutFrame::Close { .. } => break,
            }
        }
        let _ = write_half.shutdown().await;
    });

    tokio::spawn(async move {
        let mut reader = BufReader::new(read_half);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match read_bounded_line(&mut reader, &mut buf, MAX_FRAME_BYTES_CEILING + 1).await {
                Ok(Some(line)) => {
                    if in_tx.send(InFrame::Text(line)).await.is_err() {
                        break;
                    }
                }
                Ok(None) => {
                    let _ = in_tx.send(InFrame::Closed("eof".to_owned())).await;
                    break;
                }
                Err(e) if e.to_string() == "frame_too_large" => {
                    let _ = in_tx.send(InFrame::TooLarge).await;
                    break;
                }
                Err(_) => {
                    let _ = in_tx.send(InFrame::Closed("io error".to_owned())).await;
                    break;
                }
            }
        }
    });

    (out_tx, in_rx)
}

fn spawn_ws_io(
    ws: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
) -> (mpsc::Sender<OutFrame>, mpsc::Receiver<InFrame>) {
    let (mut sink, mut stream) = ws.split();
    let (out_tx, mut out_rx) = mpsc::channel::<OutFrame>(OUTBOUND_FRAME_QUEUE_CAP);
    let (in_tx, in_rx) = mpsc::channel::<InFrame>(OUTBOUND_FRAME_QUEUE_CAP);

    tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            match frame {
                OutFrame::Text(text) => {
                    if sink.send(WsMessage::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                OutFrame::Close { code, reason } => {
                    let _ = sink
                        .send(WsMessage::Close(Some(CloseFrame {
                            code: CloseCode::from(code),
                            reason: reason.into(),
                        })))
                        .await;
                    break;
                }
            }
        }
        let _ = sink.close().await;
    });

    tokio::spawn(async move {
        while let Some(next) = stream.next().await {
            match next {
                Ok(WsMessage::Text(text)) => {
                    if in_tx.send(InFrame::Text(text.to_string())).await.is_err() {
                        break;
                    }
                }
                Ok(WsMessage::Binary(_)) => {
                    let _ = in_tx.send(InFrame::BinaryFrame).await;
                    break;
                }
                Ok(WsMessage::Close(frame)) => {
                    let why = frame.map_or_else(
                        || "remote close".to_owned(),
                        |c| format!("{} {}", u16::from(c.code), c.reason),
                    );
                    let _ = in_tx.send(InFrame::Closed(why)).await;
                    break;
                }
                Ok(_) => {}
                Err(WsError::Capacity(_)) => {
                    let _ = in_tx.send(InFrame::TooLarge).await;
                    break;
                }
                Err(e) => {
                    let _ = in_tx.send(InFrame::Closed(format!("ws error: {e}"))).await;
                    break;
                }
            }
        }
    });

    (out_tx, in_rx)
}

async fn dial_ws(
    ep: &WsEndpoint,
    token: &str,
    timing: WireTiming,
) -> Result<WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>, ChannelError> {
    let mut req = ep
        .url
        .as_str()
        .into_client_request()
        .map_err(|_| ChannelError::invalid_field("url", "request_build_failed"))?;
    let auth = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| ChannelError::invalid_field("token", EndpointRefusal::Token.code()))?;
    req.headers_mut().insert("Authorization", auth);

    let tls_cfg = tls::client_config(&ep.trust).map_err(|_| connection_closed_error())?;
    let connector = match tls_cfg {
        Some(c) => Connector::Rustls(c),
        None => Connector::Plain,
    };
    let uri = req.uri().clone();
    let host = uri
        .host()
        .ok_or_else(|| ChannelError::invalid_field("url", "missing_host"))?;
    let port = uri
        .port_u16()
        .or(match uri.scheme_str() {
            Some("wss") => Some(443),
            Some("ws") => Some(80),
            _ => None,
        })
        .ok_or_else(|| ChannelError::invalid_field("url", "missing_port"))?;
    let tcp = tokio::time::timeout(
        timing.hello,
        tokio::net::TcpStream::connect(format!("{host}:{port}")),
    )
    .await
    .map_err(|_| timeout_error(ErrorScope::Connection))?
    .map_err(|_| connection_closed_error())?;
    let _ = tcp.set_nodelay(true);
    let ws_cfg = WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME_BYTES_CEILING))
        .max_frame_size(Some(MAX_FRAME_BYTES_CEILING));
    let (ws, _) = tokio::time::timeout(
        timing.hello,
        tokio_tungstenite::client_async_tls_with_config(req, tcp, Some(ws_cfg), Some(connector)),
    )
    .await
    .map_err(|_| timeout_error(ErrorScope::Connection))?
    .map_err(|e| match e {
        WsError::Http(r) if matches!(r.status().as_u16(), 401 | 403) => ChannelError::simple(
            ChannelErrorCode::AuthRevoked,
            RetryDirective::Never,
            ErrorScope::Connection,
        ),
        _ => connection_closed_error(),
    })?;
    Ok(ws)
}

// ---------------------------------------------------------------------------------------------
// `ChannelDriver` implementation for `WireChannelDriver`.

#[async_trait]
impl ChannelDriver for WireChannelDriver {
    async fn hello(&self) -> Result<ChannelHello, ChannelError> {
        Ok(self
            .session
            .hello
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone())
    }

    async fn ping(&self) -> Result<TimestampMs, ChannelError> {
        let res: PingRes = self
            .call(METHOD_PING, &EmptyParams {}, self.session.timing.call)
            .await?;
        Ok(res.time_ms)
    }

    async fn health(&self) -> Result<DriverHealth, ChannelError> {
        self.call(METHOD_HEALTH_GET, &EmptyParams {}, self.session.timing.call)
            .await
    }

    async fn disconnect(&self, req: DisconnectReq) -> Result<DisconnectRes, ChannelError> {
        let res = self
            .call(METHOD_SESSION_DISCONNECT, &req, self.session.timing.call)
            .await;
        self.close();
        res
    }

    async fn configure_capabilities(
        &self,
        req: ConfigureCapabilitiesReq,
    ) -> Result<ChannelCapabilities, ChannelError> {
        let caps: ChannelCapabilities = self
            .call(
                METHOD_CAPABILITIES_CONFIGURE,
                &req,
                self.session.timing.call,
            )
            .await?;
        if let Ok(mut h) = self.session.hello.write() {
            h.capabilities = caps.clone();
        }
        Ok(caps)
    }

    async fn subscribe(
        &self,
        req: SubscribeReq,
    ) -> Result<(SubscribeRes, mpsc::Receiver<InboundBatch>), ChannelError> {
        let cap = self.session.limits.max_unacked_batches.max(1);
        let (tx, rx) = mpsc::channel(cap);
        {
            let mut tracker = lock(&self.session.subs);
            if let Some(ActiveSubState::Bound(old_id, _)) = tracker.active.take() {
                tracker.superseded.insert(old_id);
            }
            tracker.active = Some(ActiveSubState::Pending(tx.clone()));
        }
        match self
            .call::<_, SubscribeRes>(METHOD_CHANGES_SUBSCRIBE, &req, self.session.timing.call)
            .await
        {
            Ok(res) => {
                let mut tracker = lock(&self.session.subs);
                tracker.superseded.remove(&res.subscription);
                tracker.active = Some(ActiveSubState::Bound(res.subscription.clone(), tx));
                Ok((res, rx))
            }
            Err(err) => {
                lock(&self.session.subs).active = None;
                Err(err)
            }
        }
    }

    async fn ack(&self, req: AckBatchReq) -> Result<(), ChannelError> {
        let _: EmptyRes = self
            .call(METHOD_CHANGES_ACK, &req, self.session.timing.call)
            .await?;
        Ok(())
    }

    async fn get_space(&self, space_id: &RemoteSpaceId) -> Result<SpaceMetadata, ChannelError> {
        self.call(
            METHOD_SPACES_GET,
            &SpaceGetParams {
                space_id: space_id.clone(),
            },
            self.session.timing.call,
        )
        .await
    }

    async fn list_spaces(&self, req: SpaceListReq) -> Result<SpaceListPage, ChannelError> {
        self.call(METHOD_SPACES_LIST, &req, self.session.timing.call)
            .await
    }

    async fn list_members(&self, req: MemberListReq) -> Result<MemberListPage, ChannelError> {
        self.call(METHOD_SPACES_MEMBERS, &req, self.session.timing.call)
            .await
    }

    async fn lookup_principals(
        &self,
        req: ProfileLookupReq,
    ) -> Result<ProfileLookupRes, ChannelError> {
        self.call(METHOD_PEOPLE_LOOKUP, &req, self.session.timing.call)
            .await
    }

    async fn open_direct_space(
        &self,
        req: OpenDirectSpaceReq,
    ) -> Result<SpaceMetadata, ChannelError> {
        self.call(METHOD_SPACES_OPEN_DIRECT, &req, self.session.timing.call)
            .await
    }

    async fn get_messages(
        &self,
        req: GetMessagesReq,
    ) -> Result<Vec<Option<MessageCreatedEvent>>, ChannelError> {
        let res: GetMessagesRes = self
            .call(METHOD_MESSAGES_GET, &req, self.session.timing.history)
            .await?;
        Ok(res.messages)
    }

    async fn list_history(&self, req: HistoryReq) -> Result<HistoryPage, ChannelError> {
        self.call(METHOD_MESSAGES_HISTORY, &req, self.session.timing.history)
            .await
    }

    async fn list_thread_messages(
        &self,
        req: ThreadHistoryReq,
    ) -> Result<HistoryPage, ChannelError> {
        self.call(METHOD_THREADS_HISTORY, &req, self.session.timing.history)
            .await
    }

    async fn expand_forward(&self, req: ExpandForwardReq) -> Result<ForwardedBundle, ChannelError> {
        self.call(
            METHOD_MESSAGES_EXPAND_FORWARD,
            &req,
            self.session.timing.history,
        )
        .await
    }

    async fn search_messages(&self, req: SearchReq) -> Result<HistoryPage, ChannelError> {
        self.call(METHOD_MESSAGES_SEARCH, &req, self.session.timing.history)
            .await
    }

    async fn send_message(&self, req: SendMessageReq) -> Result<MessageReceipt, ChannelError> {
        self.call(METHOD_MESSAGES_SEND, &req, self.session.timing.call)
            .await
    }

    async fn edit_message(&self, req: EditMessageReq) -> Result<EditReceipt, ChannelError> {
        self.call(METHOD_MESSAGES_EDIT, &req, self.session.timing.call)
            .await
    }

    async fn delete_message(&self, req: DeleteMessageReq) -> Result<(), ChannelError> {
        let _: EmptyRes = self
            .call(METHOD_MESSAGES_DELETE, &req, self.session.timing.call)
            .await?;
        Ok(())
    }

    async fn mutate_reaction(
        &self,
        req: ReactionReq,
    ) -> Result<Option<ReactionReceipt>, ChannelError> {
        self.call(METHOD_REACTIONS_MUTATE, &req, self.session.timing.call)
            .await
    }

    async fn mark_read(&self, req: MarkReadReq) -> Result<(), ChannelError> {
        let _: EmptyRes = self
            .call(METHOD_MESSAGES_MARK_READ, &req, self.session.timing.call)
            .await?;
        Ok(())
    }

    async fn send_typing(&self, req: TypingReq) -> Result<(), ChannelError> {
        let _: EmptyRes = self
            .call(METHOD_SIGNALS_TYPING, &req, self.session.timing.call)
            .await?;
        Ok(())
    }

    async fn ack_interaction(
        &self,
        interaction_id: &InteractionId,
        ack: InteractionAck,
    ) -> Result<(), ChannelError> {
        let _: EmptyRes = self
            .call(
                METHOD_INTERACTIONS_ACK,
                &InteractionAckParams {
                    interaction_id: interaction_id.clone(),
                    ack,
                },
                self.session.timing.call,
            )
            .await?;
        Ok(())
    }

    async fn download_media(&self, req: MediaDownloadReq) -> Result<MediaPayload, ChannelError> {
        let started = Instant::now();
        let res = match &self.session.media {
            #[cfg(unix)]
            MediaChannel::UnixSocket { path } => {
                media::unix_download_media(path, req, self.session.timing.media).await
            }
            MediaChannel::Http {
                endpoint,
                token,
                client,
            } => media::http_download_media(endpoint, token.as_str(), client, req).await,
            MediaChannel::InProcess(drv) => drv.download_media(req).await,
            MediaChannel::Disabled => Err(ChannelError::capability_unsupported(
                CapabilityKey::Attachments,
                CapabilityGapReason::PlatformUnsupported,
            )),
        };
        let label = match &res {
            Ok(_) => "ok",
            Err(e) => e.code.as_code(),
        };
        self.session
            .meters
            .record_call("media.download", label, started.elapsed().as_secs_f64());
        res
    }

    async fn upload_media(&self, req: MediaUploadReq) -> Result<MediaUploadRes, ChannelError> {
        let started = Instant::now();
        let res = match &self.session.media {
            #[cfg(unix)]
            MediaChannel::UnixSocket { path } => {
                media::unix_upload_media(path, req, self.session.timing.media).await
            }
            MediaChannel::Http {
                endpoint,
                token,
                client,
            } => media::http_upload_media(endpoint, token.as_str(), client, req).await,
            MediaChannel::InProcess(drv) => drv.upload_media(req).await,
            MediaChannel::Disabled => Err(ChannelError::capability_unsupported(
                CapabilityKey::Attachments,
                CapabilityGapReason::PlatformUnsupported,
            )),
        };
        let label = match &res {
            Ok(_) => "ok",
            Err(e) => e.code.as_code(),
        };
        self.session
            .meters
            .record_call("media.upload", label, started.elapsed().as_secs_f64());
        res
    }

    async fn profile_call(&self, req: ProfileCallReq) -> Result<ProfileCallRes, ChannelError> {
        self.call(METHOD_PROFILE_CALL, &req, self.session.timing.call)
            .await
    }

    async fn directory_self_context(&self) -> Result<DirectorySelfContext, ChannelError> {
        let ctx: DirectorySelfContext = self
            .call(
                METHOD_DIRECTORY_SELF_CONTEXT,
                &EmptyParams {},
                self.session.timing.call,
            )
            .await?;
        let hello = self
            .session
            .hello
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        validate_directory_self_context(&ctx, &hello)?;
        Ok(ctx)
    }

    async fn directory_lookup_people(
        &self,
        req: DirectoryLookupReq,
    ) -> Result<DirectoryLookupRes, ChannelError> {
        let res: DirectoryLookupRes = self
            .call(
                METHOD_DIRECTORY_PEOPLE_LOOKUP,
                &req,
                self.session.timing.call,
            )
            .await?;
        for person in &res.people {
            person.validate()?;
        }
        Ok(res)
    }

    async fn directory_list_departments(
        &self,
        req: DepartmentListReq,
    ) -> Result<DepartmentListPage, ChannelError> {
        let page: DepartmentListPage = self
            .call(
                METHOD_DIRECTORY_DEPARTMENTS_LIST,
                &req,
                self.session.timing.call,
            )
            .await?;
        for dept in &page.departments {
            dept.validate()?;
        }
        Ok(page)
    }

    async fn directory_list_department_members(
        &self,
        req: DepartmentMembersReq,
    ) -> Result<OrgPersonPage, ChannelError> {
        let page: OrgPersonPage = self
            .call(
                METHOD_DIRECTORY_DEPARTMENT_MEMBERS,
                &req,
                self.session.timing.call,
            )
            .await?;
        for person in &page.people {
            person.validate()?;
        }
        Ok(page)
    }

    async fn directory_search_people(
        &self,
        req: DirectorySearchReq,
    ) -> Result<OrgPersonPage, ChannelError> {
        let page: OrgPersonPage = self
            .call(
                METHOD_DIRECTORY_PEOPLE_SEARCH,
                &req,
                self.session.timing.call,
            )
            .await?;
        for person in &page.people {
            person.validate()?;
        }
        Ok(page)
    }

    async fn open_turn(&self, req: OpenTurnReq) -> Result<TurnHandle, ChannelError> {
        self.call(METHOD_TURNS_OPEN, &req, self.session.timing.call)
            .await
    }

    async fn push_turn_event(&self, req: TurnEventReq) -> Result<(), ChannelError> {
        let _: EmptyRes = self
            .call(METHOD_TURNS_EVENT, &req, self.session.timing.call)
            .await?;
        Ok(())
    }

    async fn close_turn(&self, req: CloseTurnReq) -> Result<TurnReceipt, ChannelError> {
        self.call(METHOD_TURNS_CLOSE, &req, self.session.timing.call)
            .await
    }

    async fn prompt_approval(
        &self,
        req: PromptApprovalReq,
    ) -> Result<MessageReceipt, ChannelError> {
        self.call(METHOD_TURNS_PROMPT_APPROVAL, &req, self.session.timing.call)
            .await
    }

    async fn settle_approval(&self, req: SettleApprovalReq) -> Result<EditReceipt, ChannelError> {
        self.call(METHOD_TURNS_SETTLE_APPROVAL, &req, self.session.timing.call)
            .await
    }

    async fn prompt_human_input(
        &self,
        req: PromptHumanInputReq,
    ) -> Result<MessageReceipt, ChannelError> {
        self.call(METHOD_TURNS_PROMPT_INPUT, &req, self.session.timing.call)
            .await
    }

    async fn settle_human_input(
        &self,
        req: SettleHumanInputReq,
    ) -> Result<EditReceipt, ChannelError> {
        self.call(METHOD_TURNS_SETTLE_INPUT, &req, self.session.timing.call)
            .await
    }

    async fn send_proactive_notify(
        &self,
        req: ProactiveNotifyReq,
    ) -> Result<MessageReceipt, ChannelError> {
        self.call(METHOD_TURNS_NOTIFY, &req, self.session.timing.call)
            .await
    }
}

/// Validates a [`DirectorySelfContext`] response against `channel.v2` protocol bounds and locks
/// its tenant identity to the negotiated [`ChannelHello::tenant`].
pub fn validate_directory_self_context(
    ctx: &DirectorySelfContext,
    hello: &ChannelHello,
) -> Result<(), ChannelError> {
    ctx.tenant.validate()?;
    ctx.self_profile.validate()?;
    if ctx.tenant.kind != hello.tenant.kind {
        return Err(ChannelError::invalid_field(
            "directory_self_context.tenant.kind",
            "tenant_kind_mismatch",
        ));
    }
    if hello.tenant.kind == TenantKind::Enterprise {
        if let Some(expected_key) = hello.tenant.tenant_key.as_ref() {
            if ctx.tenant.tenant_key.as_ref() != Some(expected_key) {
                return Err(ChannelError::invalid_field(
                    "directory_self_context.tenant.tenant_key",
                    "tenant_key_mismatch",
                ));
            }
        } else if let Some(ctx_key) = ctx.tenant.tenant_key.as_ref()
            && ctx_key != &hello.realm
        {
            return Err(ChannelError::invalid_field(
                "directory_self_context.tenant.tenant_key",
                "tenant_key_mismatch",
            ));
        }
    }
    if ctx.manager_chain.len() > MAX_REPORTING_CHAIN_HOPS {
        return Err(ChannelError::invalid_field(
            "directory_self_context.manager_chain",
            "exceeds_max_hops",
        ));
    }
    let mut seen_mgrs = HashSet::with_capacity(ctx.manager_chain.len());
    for mgr in &ctx.manager_chain {
        mgr.validate()?;
        if !seen_mgrs.insert(mgr.principal.id.clone()) {
            return Err(ChannelError::invalid_field(
                "directory_self_context.manager_chain",
                "duplicate_or_cycle",
            ));
        }
    }
    if ctx.direct_reports.len() > MAX_DIRECT_REPORTS_SEED {
        return Err(ChannelError::invalid_field(
            "directory_self_context.direct_reports",
            "exceeds_max_direct_reports",
        ));
    }
    for report in &ctx.direct_reports {
        report.validate()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use steve_channel_api::{
        AccountMode, AuthState, CapabilityState, DepartmentId, DepartmentRef, OrgMemberProfile,
        OrgPersonRecord, PlatformCode, PluginId, PrincipalRef, RealmId, TenantInfo, WritePolicy,
    };

    #[tokio::test]
    async fn pending_entry_is_removed_when_rpc_future_is_dropped() {
        let (out_tx, mut out_rx) = mpsc::channel::<OutFrame>(4);
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let closed = CancellationToken::new();
        let meters = Arc::new(PluginSessionMeters::new("test_plugin"));

        let out_tx_c = out_tx.clone();
        let pending_c = pending.clone();
        let closed_c = closed.clone();
        let meters_c = meters.clone();
        let handle = tokio::spawn(async move {
            send_rpc_raw::<EmptyParams, PingRes>(
                &meters_c,
                &out_tx_c,
                &pending_c,
                &closed_c,
                42,
                METHOD_PING,
                &EmptyParams {},
                MAX_FRAME_BYTES_CEILING,
                Duration::from_secs(30),
            )
            .await
        });

        // Wait until request frame is queued (entry inserted in `pending`).
        let sent = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
            .await
            .expect("frame sent");
        assert!(matches!(sent, Some(OutFrame::Text(_))));
        assert!(lock(&pending).contains_key(&42));

        // Cancel/drop the in-flight RPC future and verify the Drop guard clears `pending`.
        handle.abort();
        let _ = handle.await;
        assert!(
            !lock(&pending).contains_key(&42),
            "pending map must not leak entries when RPC future is cancelled"
        );
    }

    fn sample_hello(tenant: TenantInfo) -> ChannelHello {
        fn unavail<T>() -> CapabilityState<T> {
            CapabilityState::unavailable(CapabilityGapReason::PlatformUnsupported)
        }
        ChannelHello {
            protocol_version: CHANNEL_PROTOCOL_VERSION,
            plugin_id: PluginId::from("test-plugin"),
            plugin_version: "1.0.0".to_owned(),
            platform_code: PlatformCode::from("testim"),
            profiles: Vec::new(),
            account_mode: AccountMode::DelegatedUser,
            realm: RealmId::from("tenant_a"),
            tenant,
            self_org_profile: None,
            self_principal: PrincipalRef::human("u_self", "Self"),
            auth_state: AuthState::Ready,
            write_policy: WritePolicy::Allowed,
            time_precision_ms: 1_000,
            time_ms: TimestampMs::now_utc(),
            limits: ChannelLimits::default(),
            capabilities: ChannelCapabilities {
                threads: unavail(),
                reply_quote: unavail(),
                rich_text: unavail(),
                attachments: unavail(),
                cards: unavail(),
                editing: unavail(),
                deletion: unavail(),
                reactions: unavail(),
                read_state: unavail(),
                history: unavail(),
                audience: unavail(),
                interactivity: unavail(),
                signals: unavail(),
                native_links: unavail(),
                directory: unavail(),
                live_turn: unavail(),
            },
        }
    }

    #[test]
    fn validate_directory_self_context_locks_tenant_key_and_bounds() {
        let hello = sample_hello(TenantInfo::enterprise("tenant_a", "Acme"));
        let mut ctx = DirectorySelfContext {
            tenant: TenantInfo::enterprise("tenant_b", "Evil Corp"),
            self_profile: OrgMemberProfile {
                department_chain: vec![DepartmentRef {
                    id: DepartmentId::from("d1"),
                    name: "Eng".to_owned(),
                    parent_id: None,
                }],
                title: Some("Engineer".to_owned()),
                work_location: None,
                manager_id: None,
                active: true,
            },
            manager_chain: Vec::new(),
            direct_reports: Vec::new(),
        };
        assert!(
            validate_directory_self_context(&ctx, &hello).is_err(),
            "mismatched tenant_key must be rejected"
        );

        ctx.tenant = TenantInfo::enterprise("tenant_a", "Acme");
        assert!(validate_directory_self_context(&ctx, &hello).is_ok());

        // Cycle/duplicate in manager_chain must be rejected.
        let mgr = OrgPersonRecord {
            principal: PrincipalRef::human("u_mgr", "Boss"),
            tenant_key: Some(RealmId::from("tenant_a")),
            department_chain: Vec::new(),
            title: None,
            manager_id: None,
            active: true,
        };
        ctx.manager_chain = vec![mgr.clone(), mgr];
        assert!(
            validate_directory_self_context(&ctx, &hello).is_err(),
            "duplicate manager in chain must be rejected"
        );
    }

    /// Runs a closure inside `select!` after `rx` has polled `Pending` and before `closed` is polled.
    struct MidPoll<F>(Option<F>);

    impl<F: FnOnce() -> std::task::Poll<()> + Unpin> std::future::Future for MidPoll<F> {
        type Output = ();

        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<()> {
            match self.0.take() {
                Some(f) => f(),
                None => std::task::Poll::Pending,
            }
        }
    }

    #[tokio::test]
    async fn response_delivered_before_close_wins_mid_poll() {
        let (tx, rx) = oneshot::channel();
        let closed = CancellationToken::new();
        let timeout = MidPoll(Some(|| {
            let _ = tx.send(Err(ChannelError {
                code: ChannelErrorCode::UnsupportedVersion,
                retry: RetryDirective::Never,
                scope: ErrorScope::Connection,
                detail: steve_channel_api::ErrorDetail::UnsupportedVersion {
                    supported: vec![CHANNEL_PROTOCOL_VERSION],
                },
                platform_raw_code: None,
            }));
            closed.cancel();
            std::task::Poll::Pending
        }));
        let res: Result<serde_json::Value, ChannelError> =
            wait_rpc_response_with(rx, timeout, &closed).await;
        assert!(
            matches!(
                res,
                Err(ChannelError {
                    code: ChannelErrorCode::UnsupportedVersion,
                    detail: steve_channel_api::ErrorDetail::UnsupportedVersion { ref supported },
                    ..
                }) if supported == &vec![CHANNEL_PROTOCOL_VERSION]
            ),
            "{res:?}"
        );
    }

    #[tokio::test]
    async fn response_delivered_before_timeout_wins_mid_poll() {
        let (tx, rx) = oneshot::channel();
        let closed = CancellationToken::new();
        let timeout = MidPoll(Some(|| {
            let raw = RawValue::from_string(r#"{"ok":true}"#.to_owned()).expect("valid json");
            let _ = tx.send(Ok(raw));
            std::task::Poll::Ready(())
        }));
        let res: Result<serde_json::Value, ChannelError> =
            wait_rpc_response_with(rx, timeout, &closed).await;
        assert_eq!(res, Ok(serde_json::json!({ "ok": true })));
    }

    #[tokio::test]
    async fn malformed_response_delivered_before_close_returns_decode_failed() {
        let (tx, rx) = oneshot::channel();
        let closed = CancellationToken::new();
        let timeout = MidPoll(Some(|| {
            let raw = RawValue::from_string(r#""wrong-shape""#.to_owned()).expect("valid json");
            let _ = tx.send(Ok(raw));
            closed.cancel();
            std::task::Poll::Pending
        }));
        let res: Result<u64, ChannelError> = wait_rpc_response_with(rx, timeout, &closed).await;
        assert!(
            matches!(
                res,
                Err(ChannelError {
                    code: ChannelErrorCode::InvalidRequest,
                    ..
                })
            ),
            "{res:?}"
        );
    }

    #[tokio::test]
    async fn close_without_response_returns_closed_error() {
        let (_tx, rx) = oneshot::channel();
        let closed = CancellationToken::new();
        let timeout = MidPoll(Some(|| {
            closed.cancel();
            std::task::Poll::Pending
        }));
        let res: Result<serde_json::Value, ChannelError> =
            wait_rpc_response_with(rx, timeout, &closed).await;
        assert_eq!(res, Err(connection_closed_error()));
    }

    #[tokio::test]
    async fn timeout_without_response_or_close_returns_timeout() {
        let (_tx, rx) = oneshot::channel();
        let closed = CancellationToken::new();
        let timeout = MidPoll(Some(|| std::task::Poll::Ready(())));
        let res: Result<serde_json::Value, ChannelError> =
            wait_rpc_response_with(rx, timeout, &closed).await;
        assert_eq!(res, Err(timeout_error(ErrorScope::Operation)));
    }

    #[tokio::test]
    async fn dropped_sender_before_timeout_returns_closed_error() {
        let (tx, rx) = oneshot::channel();
        let closed = CancellationToken::new();
        let timeout = MidPoll(Some(|| {
            drop(tx);
            std::task::Poll::Ready(())
        }));
        let res: Result<serde_json::Value, ChannelError> =
            wait_rpc_response_with(rx, timeout, &closed).await;
        assert_eq!(res, Err(connection_closed_error()));
    }
}
