//! Scripted `ext_ws` integration tests for `channel.v2` DM membership sync, empty-name cooldown
//! separation, `reconcile_v2_member_snapshot` derivations, `!can_list_members` 1:1 DM
//! reconciliation, fail-closed guarantees, and `Disclosure` check interaction.

#[path = "support/digest_env.rs"]
mod digest_env;

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use digest_env::TestEnv;
use serde_json::json;
use steve_channel_api::{
    AckBatchReq, ActorOrigin, AssetId, AudienceSpec, CapabilityGapReason, CapabilityState,
    ChannelCapabilities, ChannelDriver, ChannelError, ChannelHello, CloseTurnReq,
    ConfigureCapabilitiesReq, DeleteMessageReq, DepartmentListPage, DepartmentListReq,
    DepartmentMembersReq, DirectoryLookupReq, DirectoryLookupRes, DirectorySearchReq,
    DirectorySelfContext, DisconnectReq, DisconnectRes, DriverHealth, EditMessageReq, EditReceipt,
    EventId, ExpandForwardReq, ExternalBoundary, ForwardedBundle, GetMessagesReq, HistoryPage,
    HistoryReq, InboundBatch, InboundEnvelope, InboundEvent, InteractionAck, InteractionId,
    MarkReadReq, MediaDownloadReq, MediaPayload, MediaUploadReq, MediaUploadRes, MemberListPage,
    MemberListReq, MemberRole, MembershipChangeKind, MembershipEvent, MessageContent,
    MessageCreatedEvent, MessageLocator, MessageReceipt, OpenDirectSpaceReq, OpenTurnReq,
    OrgPersonPage, PlatformMessageId, PrincipalId, PrincipalKind, PrincipalRef, ProactiveNotifyReq,
    ProfileCallReq, ProfileCallRes, ProfileLookupReq, ProfileLookupRes, PromptApprovalReq,
    PromptHumanInputReq, ReactionReceipt, ReactionReq, RemoteSpaceId, SearchReq, SendMessageReq,
    SettleApprovalReq, SettleHumanInputReq, SpaceChangeKind, SpaceKind as V2SpaceKind,
    SpaceListPage, SpaceListReq, SpaceMember, SpaceMetadata, SpaceUpdatedEvent, SubscribeReq,
    SubscribeRes, ThreadHistoryReq, TimestampMs, TurnEventReq, TurnHandle, TurnReceipt, TypingReq,
};
use steve_channel_wire::{DEFAULT_TEST_WS_TOKEN, WireTiming, WsChannelServer};
use steve_channels::adapters::ext_ws::{self, ExtWs, ExtWsHook};
use steve_channels::disclosure::{self, AudienceReason, AudienceScope, CHECK_HEAD};
use steve_channels::fake::v2::{
    CapabilityProfile, DEFAULT_BOT_ID, DEFAULT_OWNER_ID, DEFAULT_PEER_ID, FakeChannelDriver,
};
use steve_channels::inbound_v2::{self, InboundV2Outcome};
use steve_channels::lifecycle::ConnectionRuntime;
use steve_channels::respond::SUBJECT_MESSAGE;
use steve_channels::spaces::{self, NewSpace};
use steve_channels::v2_session;
use steve_channels::{Channels, Disclosure, OutLink, Outbox, Replies};
use steve_flow::{FlowSetup, LinearExecutor, testkit::FakeCore};
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::accounts::service::ensure_seeds;
use steve_modules::outbound::{CheckCx, KnowledgeUse, OutboundCheck, Verdict};
use steve_modules::testkit::{ME, OTHER, WS, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_runtime::testkit::{EVENTUALLY, eventually};
use steve_store::base::Level;
use steve_store::channel_spaces::{registration, v2 as space_v2};
use steve_store::testkit::channels::seed;
use steve_types::Notification;
use zeroize::Zeroizing;

#[derive(Clone)]
struct ScriptedSpace {
    meta: SpaceMetadata,
    page: MemberListPage,
}

#[derive(Clone)]
struct ListMembersBarrier {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

struct ActiveListGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for ActiveListGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}

type PagedMemberOverrides = HashMap<(String, Option<String>), (MemberListPage, Duration)>;

/// Scripted `ChannelDriver` delegating WebSocket transport / subscriptions to [`FakeChannelDriver`]
/// while allowing exact `Option` metadata/pagination overrides (including `None` counts that
/// `FakeChannelDriver::upsert_space` auto-populates) and tracking per-space RPC counts.
struct ScriptedDmDriver {
    inner: Arc<FakeChannelDriver>,
    overrides: Mutex<HashMap<String, ScriptedSpace>>,
    paged_overrides: Mutex<PagedMemberOverrides>,
    get_space_calls: Mutex<HashMap<String, usize>>,
    list_members_calls: Mutex<HashMap<String, usize>>,
    list_members_completed: Mutex<HashMap<String, usize>>,
    get_space_barriers: Mutex<HashMap<String, ListMembersBarrier>>,
    list_members_barriers: Mutex<HashMap<String, ListMembersBarrier>>,
    configure_caps_barrier: Mutex<Option<ListMembersBarrier>>,
    active_list_members: Arc<AtomicUsize>,
    peak_list_members: AtomicUsize,
}

impl ScriptedDmDriver {
    fn new(inner: Arc<FakeChannelDriver>) -> Self {
        Self {
            inner,
            overrides: Mutex::new(HashMap::new()),
            paged_overrides: Mutex::new(HashMap::new()),
            get_space_calls: Mutex::new(HashMap::new()),
            list_members_calls: Mutex::new(HashMap::new()),
            list_members_completed: Mutex::new(HashMap::new()),
            get_space_barriers: Mutex::new(HashMap::new()),
            list_members_barriers: Mutex::new(HashMap::new()),
            configure_caps_barrier: Mutex::new(None),
            active_list_members: Arc::new(AtomicUsize::new(0)),
            peak_list_members: AtomicUsize::new(0),
        }
    }

    fn set_configure_caps_barrier(
        &self,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) {
        *self.configure_caps_barrier.lock().unwrap() =
            Some(ListMembersBarrier { entered, release });
    }

    fn set_member_page(
        &self,
        space_id: &str,
        token: Option<&str>,
        page: MemberListPage,
        delay: Duration,
    ) {
        self.paged_overrides.lock().unwrap().insert(
            (space_id.to_owned(), token.map(ToOwned::to_owned)),
            (page, delay),
        );
    }

    fn set_get_space_barrier(
        &self,
        space_id: &str,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) {
        self.get_space_barriers
            .lock()
            .unwrap()
            .insert(space_id.to_owned(), ListMembersBarrier { entered, release });
    }

    fn clear_get_space_barrier(&self, space_id: &str) {
        self.get_space_barriers.lock().unwrap().remove(space_id);
    }

    fn set_list_members_barrier(
        &self,
        space_id: &str,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) {
        self.list_members_barriers
            .lock()
            .unwrap()
            .insert(space_id.to_owned(), ListMembersBarrier { entered, release });
    }

    fn clear_list_members_barrier(&self, space_id: &str) {
        self.list_members_barriers.lock().unwrap().remove(space_id);
    }

    fn completed_list_members(&self, space_id: &str) -> usize {
        self.list_members_completed
            .lock()
            .unwrap()
            .get(space_id)
            .copied()
            .unwrap_or(0)
    }

    fn active_list_members(&self) -> usize {
        self.active_list_members.load(Ordering::SeqCst)
    }

    fn peak_list_members(&self) -> usize {
        self.peak_list_members.load(Ordering::SeqCst)
    }

    fn reset_peak_list_members(&self) {
        self.peak_list_members
            .store(self.active_list_members(), Ordering::SeqCst);
    }

    fn set_space(&self, meta: SpaceMetadata, page: MemberListPage) {
        let key = meta.space_id.as_str().to_owned();
        let members = page.members.clone();
        let complete = page.complete;
        self.inner.upsert_space(meta.clone(), members, complete);
        self.overrides
            .lock()
            .unwrap()
            .insert(key, ScriptedSpace { meta, page });
    }

    fn get_space_calls(&self, space_id: &str) -> usize {
        self.get_space_calls
            .lock()
            .unwrap()
            .get(space_id)
            .copied()
            .unwrap_or(0)
    }

    fn list_members_calls(&self, space_id: &str) -> usize {
        self.list_members_calls
            .lock()
            .unwrap()
            .get(space_id)
            .copied()
            .unwrap_or(0)
    }
}

#[async_trait]
impl ChannelDriver for ScriptedDmDriver {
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
        let barrier = self.configure_caps_barrier.lock().unwrap().take();
        if let Some(b) = barrier {
            b.entered.notify_one();
            b.release.notified().await;
        }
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
        // Snapshot override + barrier before yielding so tests updating `set_space` during the
        // barrier still deliver the stale in-flight `get_space` metadata when released.
        let snapshot = self
            .overrides
            .lock()
            .unwrap()
            .get(space_id.as_str())
            .map(|ov| ov.meta.clone());
        let barrier = self
            .get_space_barriers
            .lock()
            .unwrap()
            .get(space_id.as_str())
            .cloned();
        if let Some(b) = barrier {
            let released = b.release.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            b.entered.notify_waiters();
            released.await;
        }
        if let Some(meta) = snapshot {
            return Ok(meta);
        }
        self.inner.get_space(space_id).await
    }
    async fn list_spaces(&self, req: SpaceListReq) -> Result<SpaceListPage, ChannelError> {
        self.inner.list_spaces(req).await
    }
    async fn list_members(&self, req: MemberListReq) -> Result<MemberListPage, ChannelError> {
        *self
            .list_members_calls
            .lock()
            .unwrap()
            .entry(req.space_id.as_str().to_owned())
            .or_default() += 1;
        let now_active = self.active_list_members.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak_list_members
            .fetch_max(now_active, Ordering::SeqCst);
        let _active_guard = ActiveListGuard {
            active: Arc::clone(&self.active_list_members),
        };
        // Snapshot scripted payload upon RPC entry (before parking on any barrier) so concurrent
        // `set_space` updates emulate real in-flight provider responses returning stale snapshots.
        let paged_snapshot = self
            .paged_overrides
            .lock()
            .unwrap()
            .get(&(req.space_id.as_str().to_owned(), req.page_token.clone()))
            .cloned();
        let override_snapshot = self
            .overrides
            .lock()
            .unwrap()
            .get(req.space_id.as_str())
            .map(|ov| ov.page.clone());
        let barrier = self
            .list_members_barriers
            .lock()
            .unwrap()
            .get(req.space_id.as_str())
            .cloned();
        if let Some(b) = barrier {
            let wait = b.release.notified();
            tokio::pin!(wait);
            wait.as_mut().enable();
            b.entered.notify_waiters();
            wait.await;
        }
        if let Some((_, delay)) = &paged_snapshot
            && !delay.is_zero()
        {
            tokio::time::sleep(*delay).await;
        }
        let can_list = self
            .inner
            .hello()
            .await?
            .capabilities
            .audience
            .spec()
            .is_some_and(|a| a.can_list_members);
        if !can_list {
            return Err(ChannelError::capability_unsupported(
                steve_channel_api::CapabilityKey::Audience,
                CapabilityGapReason::PlatformUnsupported,
            ));
        }
        let res = if let Some((page, _)) = paged_snapshot {
            Ok(page)
        } else if let Some(page) = override_snapshot {
            Ok(page)
        } else {
            self.inner.list_members(req.clone()).await
        };
        *self
            .list_members_completed
            .lock()
            .unwrap()
            .entry(req.space_id.as_str().to_owned())
            .or_default() += 1;
        res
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
        self.inner.profile_call(req).await
    }
}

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

enum AudienceTestEnv {
    Digest(TestEnv),
    Direct(steve_modules::testkit::TestEnv),
}

impl std::ops::Deref for AudienceTestEnv {
    type Target = steve_modules::testkit::TestEnv;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Digest(inner) => inner,
            Self::Direct(inner) => inner,
        }
    }
}

impl std::ops::DerefMut for AudienceTestEnv {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Digest(inner) => inner,
            Self::Direct(inner) => inner,
        }
    }
}

impl Drop for AudienceTestEnv {
    fn drop(&mut self) {
        if let Self::Direct(inner) = self
            && !std::thread::panicking()
        {
            steve_store::testkit::digest::audit(inner.store()).unwrap();
        }
    }
}

struct Harness {
    env: AudienceTestEnv,
    _keys: tempfile::TempDir,
    conns: Connections,
    channels: Channels,
    disclosure: Disclosure,
    tx: tokio::sync::mpsc::Sender<Notification>,
}

impl Harness {
    fn new() -> Self {
        Self::build(false, |_| {})
    }

    fn observing(observe: impl Fn(&steve_store::BusEvent) + Send + Sync + 'static) -> Self {
        Self::build(true, observe)
    }

    fn build(
        with_observer: bool,
        observe: impl Fn(&steve_store::BusEvent) + Send + Sync + 'static,
    ) -> Self {
        let setup = FlowSetup::new(Arc::new(FakeCore::default()));
        let disclosure = Disclosure::new();
        let link = OutLink::new();
        let (reg_disclosure, reg_link) = (disclosure.clone(), link.clone());
        let env = if with_observer {
            AudienceTestEnv::Direct(steve_modules::testkit::TestEnv::observing(
                |r| {
                    setup.register(r);
                    connections::register(r);
                    r.outbound_check(Box::new(reg_disclosure.clone()));
                    r.decision(SUBJECT_MESSAGE, reg_link.handler());
                },
                observe,
            ))
        } else {
            AudienceTestEnv::Digest(TestEnv::new(|r| {
                setup.register(r);
                connections::register(r);
                r.outbound_check(Box::new(reg_disclosure.clone()));
                r.decision(SUBJECT_MESSAGE, reg_link.handler());
            }))
        };
        disclosure.bind(env.store().clone(), env.gateway.clone());
        link.bind_clock(env.clock.clone());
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
        // Script a fail-leak response whenever the disclosure check model is invoked so tests can
        // verify 0 model calls on `Private` / internal-public `Workspace` and 1 call on private
        // knowledge sent to a 2-human DM.
        env.gateway.script(
            CHECK_HEAD,
            r#"{"verdict":"leak","spans":[{"text":"秘密","reason":"仅主人可见","basis":"private"}]}"#,
        );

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
        let outbox = Arc::new(Outbox::new(link));
        let replies = Arc::new(Replies::new().outbound(outbox.clone()));
        let flow = setup
            .connections(conns.clone())
            .build(env.modules.clone(), Arc::new(LinearExecutor));
        let channels =
            Channels::builder(env.modules.clone(), conns.clone(), Arc::new(flow.clone()))
                .decl(ext_ws::decl())
                .decl(ext_ws::bot_decl())
                .adapter(bot_ext.clone())
                .responder(replies)
                .flow(flow)
                .reactor(outbox)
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
                Arc::new(ExtWsHook::new(channels.clone(), self_ext)),
            )
            .hook(
                ext_ws::BOT_ADAPTER,
                Some(ext_ws::bot_decl()),
                Arc::new(ExtWsHook::new(channels.clone(), bot_ext)),
            )
            .build();
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        let _handle = rt.start(rx);
        Self {
            env,
            _keys: keys,
            conns,
            channels,
            disclosure,
            tx,
        }
    }

    async fn flush_events(&self) {
        for ev in self.env.take_events() {
            let _ = self.tx.send(steve_modules::testkit::notification(ev)).await;
        }
    }

    async fn create_registered_conn(
        &self,
        adapter: &str,
        driver: Arc<dyn ChannelDriver>,
    ) -> (String, Arc<steve_channels::drivers::BoundDriver>) {
        let srv = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, driver.clone())
            .await
            .expect("start bootstrap ws server");
        let mut fields = BTreeMap::new();
        fields.insert(ext_ws::URL.to_string(), Zeroizing::new(srv.ws_url()));
        fields.insert(
            ext_ws::TOKEN.to_string(),
            Zeroizing::new(DEFAULT_TEST_WS_TOKEN.to_string()),
        );
        let conn = self
            .conns
            .create(&caller(WS, ME), adapter, &fields, json!({}))
            .await
            .expect("create connection")
            .id;
        let _ = self.env.take_events();
        drop(srv);
        seed::connections::set_connection_status_ok(self.env.store(), &conn).unwrap();
        let bound = v2_session::register_v2_driver(
            &self.channels,
            WS,
            &conn,
            driver,
            Duration::from_secs(5),
        )
        .await
        .expect("register v2 driver");
        (conn, bound)
    }

    fn seed_owner_and_peer_workspace_accounts(&self) {
        self.env
            .store()
            .write(|w| -> steve_store::Result<()> {
                let owner_party = steve_modules::contacts::service::ensure_base(w, &caller(WS, ME))
                    .expect("owner base party");
                let owner_handle = format!("fake-realm-1:id:{DEFAULT_OWNER_ID}");
                if steve_store::Accounts(w)
                    .by_handle(WS, ext_ws::SYSTEM, &owner_handle)?
                    .is_none()
                {
                    steve_store::Accounts(w).insert(
                        WS,
                        &steve_store::account_rows::NewAccount {
                            system_id: ext_ws::SYSTEM.into(),
                            family: ext_ws::SYSTEM.into(),
                            party_id: owner_party.id,
                            kind: "personal".into(),
                            handle: owner_handle,
                            handle_display: "Owner".into(),
                            display_name: "Owner".into(),
                            verified: true,
                            confidence: 1.0,
                            source: "sync".into(),
                            source_label: String::new(),
                        },
                    )?;
                }
                let peer_handle = format!("fake-realm-1:id:{DEFAULT_PEER_ID}");
                if steve_store::Accounts(w)
                    .by_handle(WS, ext_ws::SYSTEM, &peer_handle)?
                    .is_none()
                {
                    let mut peer_new = steve_store::NewParty::new("contact", "Ada", ME);
                    peer_new.user_id = Some(OTHER.to_owned());
                    let peer_party = w.contacts().insert(WS, &peer_new)?;
                    steve_store::Accounts(w).insert(
                        WS,
                        &steve_store::account_rows::NewAccount {
                            system_id: ext_ws::SYSTEM.into(),
                            family: ext_ws::SYSTEM.into(),
                            party_id: peer_party.id,
                            kind: "personal".into(),
                            handle: peer_handle,
                            handle_display: "Ada".into(),
                            display_name: "Ada".into(),
                            verified: true,
                            confidence: 1.0,
                            source: "sync".into(),
                            source_label: String::new(),
                        },
                    )?;
                }
                Ok(())
            })
            .unwrap();
    }

    fn store(&self) -> &steve_store::Store {
        self.env.store()
    }

    fn v2_meta(&self, conn: &str, space_ext_id: &str) -> Option<space_v2::SpaceV2Meta> {
        self.env
            .store()
            .read(|r| -> steve_channels::ChannelResult<_> {
                let Some(sp) = spaces::find_as(r, WS, conn, space_ext_id, Some("feishu"))? else {
                    return Ok(None);
                };
                Ok(space_v2::get_meta(r, &sp.id)?)
            })
            .unwrap()
    }

    fn eval_space(&self, conn: &str, space_ext_id: &str) -> disclosure::AudienceEvaluation {
        let now = self.channels.now();
        self.env
            .store()
            .read(|r| -> steve_channels::ChannelResult<_> {
                let sp = spaces::find_as(r, WS, conn, space_ext_id, Some("feishu"))?
                    .unwrap_or_else(|| panic!("missing space {space_ext_id}"));
                let (acc, _) = steve_channels::bindings::connection_account(r, WS, conn)?;
                Ok(disclosure::evaluate_space_audience(r, &sp, &acc, ME, now)?)
            })
            .unwrap()
    }

    fn count_check_model_calls(&self) -> usize {
        self.env
            .gateway
            .prompts
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.starts_with(CHECK_HEAD))
            .count()
    }
}

fn feishu_openlark_caps(can_list_members: bool) -> ChannelCapabilities {
    let mut caps = CapabilityProfile::DelegatedUser.capabilities();
    caps.audience = CapabilityState::available(AudienceSpec {
        can_list_spaces: true,
        can_list_members,
        reports_member_count: true,
        reports_external_boundary: true,
        receives_membership_events: false,
        cross_app_keys: Vec::new(),
    });
    caps
}

fn dm_meta(
    space_id: &str,
    kind: V2SpaceKind,
    member_count: Option<u64>,
    human_member_count: Option<u32>,
    bot_member_count: Option<u32>,
    external_boundary: ExternalBoundary,
) -> SpaceMetadata {
    SpaceMetadata {
        space_id: RemoteSpaceId::from(space_id),
        kind,
        name: String::new(),
        topic: None,
        avatar_url: None,
        avatar_asset_id: None,
        member_count,
        human_member_count,
        bot_member_count,
        external_boundary,
        shared_space_key: None,
        archived: false,
        native_url: None,
    }
}

fn human_member(id: &str, name: &str, role: MemberRole) -> SpaceMember {
    SpaceMember {
        principal: PrincipalRef::human(id, name),
        role,
        joined_at: None,
    }
}

fn bot_member(id: &str, name: &str) -> SpaceMember {
    SpaceMember {
        principal: PrincipalRef::bot(id, name),
        role: MemberRole::Bot,
        joined_at: None,
    }
}

fn page(members: Vec<SpaceMember>, complete: bool) -> MemberListPage {
    MemberListPage {
        members,
        next_page_token: None,
        complete,
    }
}

fn env_msg(
    ev_id: &str,
    space: &str,
    sender: PrincipalRef,
    actor_origin: ActorOrigin,
    text: &str,
    is_backfill: bool,
    at_ms: i64,
) -> InboundEnvelope {
    InboundEnvelope {
        event_id: EventId::new(ev_id),
        cursor: None,
        occurred_at: TimestampMs::new(at_ms),
        time_precision_ms: 1,
        received_at: TimestampMs::new(at_ms),
        payload: InboundEvent::MessageCreated(MessageCreatedEvent {
            locator: MessageLocator::from_platform(
                RemoteSpaceId::from(space),
                PlatformMessageId::new(format!("om_{ev_id}")),
            ),
            thread_id: None,
            root_locator: None,
            reply_to: None,
            sender,
            actor_origin,
            content: MessageContent::plain(text),
            created_at: TimestampMs::new(at_ms),
            edited_at: None,
            mentions_self: false,
            is_backfill,
            reactions: Vec::new(),
            deleted: None,
        }),
    }
}

fn private_knowledge() -> Vec<KnowledgeUse> {
    vec![KnowledgeUse {
        source_type: "memory".into(),
        source_id: "m_priv_1".into(),
        source_label: "个人上下文".into(),
        level: Level::Reasoning,
        visibility: "private".into(),
        text: "秘密只限本人可见".into(),
        seq: None,
    }]
}

fn workspace_public_knowledge() -> Vec<KnowledgeUse> {
    vec![KnowledgeUse {
        source_type: "memory".into(),
        source_id: "m_ws_pub_1".into(),
        source_label: "团队共识".into(),
        level: Level::Reasoning,
        visibility: "workspace".into(),
        text: "公开进度".into(),
        seq: None,
    }]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_ext_ws_websocket_scripted_dm_audience_flow() {
    let h = Harness::new();
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake.set_platform_code("feishu");
    fake.set_capabilities(feishu_openlark_caps(true));
    let driver = Arc::new(ScriptedDmDriver::new(fake.clone()));
    h.seed_owner_and_peer_workspace_accounts();

    let oc_self = "oc_dm_live_self_00000000000000001";
    let oc_peer = "oc_dm_live_peer_00000000000000002";
    let oc_unknown = "oc_dm_live_unkn_00000000000000003";
    let mut group_meta = dm_meta(
        "oc_grp_live_000000000000000000004",
        V2SpaceKind::Group,
        Some(2),
        Some(2),
        None,
        ExternalBoundary::InternalOnly,
    );
    group_meta.name = "未验证群".into();

    driver.set_space(
        dm_meta(
            oc_self,
            V2SpaceKind::Direct,
            Some(1),
            Some(1),
            Some(0),
            ExternalBoundary::InternalOnly,
        ),
        page(
            vec![human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member)],
            true,
        ),
    );
    driver.set_space(
        dm_meta(
            oc_peer,
            V2SpaceKind::Direct,
            Some(2),
            Some(2),
            Some(0),
            ExternalBoundary::InternalOnly,
        ),
        page(
            vec![
                human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member),
                human_member(DEFAULT_PEER_ID, "Ada", MemberRole::Member),
            ],
            true,
        ),
    );
    driver.set_space(
        dm_meta(
            oc_unknown,
            V2SpaceKind::Direct,
            Some(2),
            Some(2),
            Some(0),
            ExternalBoundary::Unknown,
        ),
        page(
            vec![
                human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member),
                human_member(DEFAULT_PEER_ID, "Ada", MemberRole::Member),
            ],
            true,
        ),
    );
    driver.set_space(
        group_meta.clone(),
        page(
            vec![
                human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Owner),
                human_member(DEFAULT_PEER_ID, "Ada", MemberRole::Member),
            ],
            true,
        ),
    );

    let srv = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, driver.clone())
        .await
        .expect("start ws server");
    let mut fields = BTreeMap::new();
    fields.insert(ext_ws::URL.to_string(), Zeroizing::new(srv.ws_url()));
    fields.insert(
        ext_ws::TOKEN.to_string(),
        Zeroizing::new(DEFAULT_TEST_WS_TOKEN.to_string()),
    );
    let conn = h
        .conns
        .create(&caller(WS, ME), ext_ws::ADAPTER, &fields, json!({}))
        .await
        .expect("create live ws connection")
        .id;
    h.flush_events().await;

    eventually("live ws driver subscribed", || async {
        h.channels.drivers().get(&conn).is_some() && fake.subscriber_count() > 0
    })
    .await;

    let oc_group = group_meta.space_id.as_str().to_owned();
    fake.inject_message(
        RemoteSpaceId::from(oc_self),
        PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
        ActorOrigin::SelfManual,
        MessageContent::plain("note to self"),
        None,
        None,
    );
    fake.inject_message(
        RemoteSpaceId::from(oc_peer),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("hi from colleague"),
        None,
        None,
    );
    fake.inject_message(
        RemoteSpaceId::from(oc_unknown),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("unknown boundary dm"),
        None,
        None,
    );
    fake.inject_message(
        RemoteSpaceId::from(oc_group.clone()),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("hello group"),
        None,
        None,
    );

    eventually("all 4 spaces ingested and reconciled over ws", || async {
        h.env
            .store()
            .read(|r| -> steve_channels::ChannelResult<bool> {
                let s_self = spaces::find_as(r, WS, &conn, oc_self, Some("feishu"))?;
                let s_peer = spaces::find_as(r, WS, &conn, oc_peer, Some("feishu"))?;
                let s_unk = spaces::find_as(r, WS, &conn, oc_unknown, Some("feishu"))?;
                let s_grp = spaces::find_as(r, WS, &conn, &oc_group, Some("feishu"))?;
                let mut all_complete = true;
                for sp in [&s_self, &s_peer, &s_unk, &s_grp] {
                    let Some(sp) = sp.as_ref() else {
                        all_complete = false;
                        break;
                    };
                    if !space_v2::get_meta(r, &sp.id)?.is_some_and(|m| m.members_complete) {
                        all_complete = false;
                        break;
                    }
                }
                Ok(all_complete
                    && s_self.is_some_and(|s| s.member_count == 1)
                    && s_peer.is_some_and(|s| s.member_count == 2)
                    && s_unk.is_some_and(|s| s.member_count == 2))
            })
            .unwrap()
    })
    .await;

    let eval_self = h.eval_space(&conn, oc_self);
    assert_eq!(eval_self.scope, AudienceScope::Private);
    assert_eq!(eval_self.reason, AudienceReason::OwnerOnly);
    assert_eq!(eval_self.recorded_people, 1);
    assert_eq!(eval_self.expected_people, 1);

    let eval_peer = h.eval_space(&conn, oc_peer);
    assert_eq!(eval_peer.scope, AudienceScope::Workspace);
    assert_eq!(eval_peer.reason, AudienceReason::WorkspaceComplete);
    assert_eq!(eval_peer.recorded_people, 2);
    assert_eq!(eval_peer.expected_people, 2);

    let eval_unk = h.eval_space(&conn, oc_unknown);
    assert_eq!(eval_unk.scope, AudienceScope::SpaceOnly);
    assert_eq!(eval_unk.reason, AudienceReason::MembershipUnverified);

    let eval_grp = h.eval_space(&conn, &oc_group);
    assert_eq!(eval_grp.scope, AudienceScope::SpaceOnly);
    assert_eq!(eval_grp.reason, AudienceReason::BotCountUnknown);

    // Owner self-chat skips the disclosure check model (0 calls even for private knowledge).
    h.env.gateway.prompts.lock().unwrap().clear();
    let self_verdict = h
        .disclosure
        .check(
            &CheckCx {
                ws: WS.into(),
                actor: ME.into(),
                internal_skip: false,
                ..Default::default()
            },
            &eval_self.audience,
            "秘密内容在这里",
            &private_knowledge(),
        )
        .await;
    assert_eq!(self_verdict.verdict, Verdict::Pass);
    assert_eq!(
        h.count_check_model_calls(),
        0,
        "owner self-chat must incur 0 disclosure model calls"
    );

    // 2-human workspace DM is Workspace (NOT Private): skips only tracked workspace-public facts,
    // and runs the check model (1 call) for private knowledge.
    let ws_pub_verdict = h
        .disclosure
        .check(
            &CheckCx {
                ws: WS.into(),
                actor: ME.into(),
                internal_skip: true,
                ..Default::default()
            },
            &eval_peer.audience,
            "公开进度更新",
            &workspace_public_knowledge(),
        )
        .await;
    assert_eq!(ws_pub_verdict.verdict, Verdict::Pass);
    assert_eq!(h.count_check_model_calls(), 0);

    let peer_priv_verdict = h
        .disclosure
        .check(
            &CheckCx {
                ws: WS.into(),
                actor: ME.into(),
                internal_skip: true,
                ..Default::default()
            },
            &eval_peer.audience,
            "秘密内容在这里",
            &private_knowledge(),
        )
        .await;
    assert_eq!(peer_priv_verdict.verdict, Verdict::Leak);
    assert_eq!(
        h.count_check_model_calls(),
        1,
        "2-human peer DM must stay Workspace and never bypass disclosure on private knowledge"
    );
    drop(srv);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backfill_empty_name_cooldown_does_not_suppress_live_dm_member_sync() {
    let h = Harness::new();
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake.set_platform_code("feishu");
    fake.set_capabilities(feishu_openlark_caps(true));
    let driver = Arc::new(ScriptedDmDriver::new(fake.clone()));
    let (conn, bound) = h
        .create_registered_conn(ext_ws::ADAPTER, driver.clone())
        .await;
    h.seed_owner_and_peer_workspace_accounts();
    let now = h.channels.now();

    let oc_self = "oc_cd_self_000000000000000000001";
    let oc_peer = "oc_cd_peer_000000000000000000002";
    driver.set_space(
        dm_meta(
            oc_self,
            V2SpaceKind::Direct,
            Some(1),
            Some(1),
            Some(0),
            ExternalBoundary::InternalOnly,
        ),
        page(
            vec![human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member)],
            true,
        ),
    );
    driver.set_space(
        dm_meta(
            oc_peer,
            V2SpaceKind::Direct,
            Some(2),
            Some(2),
            Some(0),
            ExternalBoundary::InternalOnly,
        ),
        page(
            vec![
                human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member),
                human_member(DEFAULT_PEER_ID, "Ada", MemberRole::Member),
            ],
            true,
        ),
    );

    // 1. Backfill inbound on unnamed self-chat populates empty-name cooldown (`get_space` = 1) and
    //    skips member sync (`members_complete = false`).
    let bf = inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_bf_self",
            oc_self,
            PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
            ActorOrigin::SelfManual,
            "backfill note",
            true,
            now,
        ),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert!(matches!(bf, InboundV2Outcome::StoredMessage { .. }));
    assert_eq!(driver.get_space_calls(oc_self), 1);
    assert_eq!(driver.list_members_calls(oc_self), 0);

    // 2. Live message within 60s cooldown reuses cached `SpaceMetadata` (still 1 `get_space` RPC)
    //    and runs `list_members` once, verifying the self-chat completely!
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_live_self",
            oc_self,
            PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
            ActorOrigin::SelfManual,
            "live note",
            false,
            now + 100,
        ),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert_eq!(driver.get_space_calls(oc_self), 1);
    assert_eq!(driver.list_members_calls(oc_self), 1);

    // 3. Subsequent live message skips both `get_space` and `list_members` once DM is verified.
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_live_self_2",
            oc_self,
            PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
            ActorOrigin::SelfManual,
            "third note",
            false,
            now + 200,
        ),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert_eq!(driver.get_space_calls(oc_self), 1);
    assert_eq!(driver.list_members_calls(oc_self), 1);

    let eval_self = h.eval_space(&conn, oc_self);
    assert_eq!(eval_self.scope, AudienceScope::Private);
    assert_eq!(eval_self.reason, AudienceReason::OwnerOnly);
    let sp_self = h
        .env
        .store()
        .read(|r| spaces::find_as(r, WS, &conn, oc_self, Some("feishu")))
        .unwrap()
        .unwrap();
    assert_eq!(sp_self.member_count, 1);
    assert_eq!(sp_self.bot_count, Some(0));

    // 4. Unnamed peer DM created via `SpaceUpdated(AvatarChanged)` then backfilled (arms empty-name
    //    cooldown BEFORE owner ever spoke and BEFORE live member sync), followed immediately by a live
    //    peer message -> reuses cached meta, adds `facts.account_id` human owner from snapshot, and
    //    verifies to `Workspace`.
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("ev_upd_peer"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 10),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 10),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_peer),
                change: SpaceChangeKind::AvatarChanged,
                metadata: Some(dm_meta(
                    oc_peer,
                    V2SpaceKind::Direct,
                    None,
                    None,
                    None,
                    ExternalBoundary::InternalOnly,
                )),
            }),
        },
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert_eq!(driver.get_space_calls(oc_peer), 0);
    assert_eq!(driver.list_members_calls(oc_peer), 0);

    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_bf_peer",
            oc_peer,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "backfill from ada",
            true,
            now + 15,
        ),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert_eq!(driver.get_space_calls(oc_peer), 1);
    assert_eq!(driver.list_members_calls(oc_peer), 0);

    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_live_peer",
            oc_peer,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "ping from ada",
            false,
            now + 20,
        ),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert_eq!(driver.get_space_calls(oc_peer), 1);
    assert_eq!(driver.list_members_calls(oc_peer), 1);

    let eval_peer = h.eval_space(&conn, oc_peer);
    assert_eq!(eval_peer.scope, AudienceScope::Workspace);
    assert_eq!(eval_peer.reason, AudienceReason::WorkspaceComplete);
    assert_eq!(eval_peer.recorded_people, 2);
    assert_eq!(eval_peer.expected_people, 2);

    // 5. [B3] Named unverified DM caches `get_space` across repeated backfill & live events, and
    //    an incomplete `list_members` sync enters cooldown so repeated live events do not amplify RPCs.
    let oc_named_unk = "oc_cd_named_unk_000000000000003";
    let mut named_meta = dm_meta(
        oc_named_unk,
        V2SpaceKind::Direct,
        Some(2),
        Some(2),
        Some(0),
        ExternalBoundary::Unknown,
    );
    named_meta.name = "Ada 私聊".into();
    driver.set_space(
        named_meta,
        page(
            vec![human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member)],
            false,
        ),
    );
    for idx in 0..3 {
        inbound_v2::handle_envelope_with_timeout(
            &h.channels,
            WS,
            &bound,
            env_msg(
                &format!("ev_named_bf_{idx}"),
                oc_named_unk,
                PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                ActorOrigin::SelfManual,
                "named backfill",
                true,
                now + 30 + idx,
            ),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    }
    assert_eq!(driver.get_space_calls(oc_named_unk), 1);
    assert_eq!(driver.list_members_calls(oc_named_unk), 0);

    for idx in 0..3 {
        inbound_v2::handle_envelope_with_timeout(
            &h.channels,
            WS,
            &bound,
            env_msg(
                &format!("ev_named_live_{idx}"),
                oc_named_unk,
                PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                ActorOrigin::SelfManual,
                "named live",
                false,
                now + 40 + idx,
            ),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    }
    assert_eq!(driver.get_space_calls(oc_named_unk), 1);
    assert_eq!(
        driver.list_members_calls(oc_named_unk),
        1,
        "incomplete list_members must cool down instead of firing on every live message"
    );
    assert_eq!(
        h.eval_space(&conn, oc_named_unk).scope,
        AudienceScope::SpaceOnly
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn omitted_counts_and_unknown_boundary_fail_closed_without_fabrication() {
    let h = Harness::new();
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake.set_platform_code("feishu");
    fake.set_capabilities(feishu_openlark_caps(true));
    let driver = Arc::new(ScriptedDmDriver::new(fake.clone()));
    let (conn, bound) = h
        .create_registered_conn(ext_ws::ADAPTER, driver.clone())
        .await;
    h.seed_owner_and_peer_workspace_accounts();
    let now = h.channels.now();

    // [B1] Missing bot_member_count / member_count or ExternalBoundary::Unknown MUST fail closed
    // without fabricating counts or upgrading Unknown -> InternalOnly.
    let spaces_to_test = [
        // Counterexample 1C: SelfNote with all counts None & Unknown boundary.
        (
            "oc_self_note_unk_000000000000001",
            V2SpaceKind::SelfNote,
            None,
            None,
            None,
            ExternalBoundary::Unknown,
            vec![human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member)],
            ExternalBoundary::Unknown,
            AudienceScope::SpaceOnly,
        ),
        // Counterexample 1A: silent third-party bot invisible to human-only list_members,
        // `human_member_count = Some(1)`, `bot_member_count = None`, `member_count = Some(1)`.
        (
            "oc_direct_ce1a_unk_0000000000002",
            V2SpaceKind::Direct,
            Some(1),
            Some(1),
            None,
            ExternalBoundary::Unknown,
            vec![human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member)],
            ExternalBoundary::Unknown,
            AudienceScope::SpaceOnly,
        ),
        (
            "oc_direct_ce1a_int_0000000000003",
            V2SpaceKind::Direct,
            Some(1),
            Some(1),
            None,
            ExternalBoundary::InternalOnly,
            vec![human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member)],
            ExternalBoundary::InternalOnly,
            AudienceScope::SpaceOnly,
        ),
        // Counterexample 1B: Direct DM with all counts None, InternalOnly.
        (
            "oc_direct_ce1b_omit_000000000004",
            V2SpaceKind::Direct,
            None,
            None,
            None,
            ExternalBoundary::InternalOnly,
            vec![human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member)],
            ExternalBoundary::InternalOnly,
            AudienceScope::SpaceOnly,
        ),
        // Peer DM omitting bot_member_count: never synthesizes bot_count = 0 or member_count = 2
        // and never stamps verified_conn; by `disclosure.rs:1284` a 1:1 DM with 2 identified
        // workspace humans does not require `bot_count` for `Workspace`.
        (
            "oc_direct_peer_omit_000000000005",
            V2SpaceKind::Direct,
            None,
            None,
            None,
            ExternalBoundary::InternalOnly,
            vec![
                human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member),
                human_member(DEFAULT_PEER_ID, "Ada", MemberRole::Member),
            ],
            ExternalBoundary::InternalOnly,
            AudienceScope::Workspace,
        ),
    ];

    for (idx, (ext, kind, total, h_cnt, b_cnt, boundary, mems, exp_boundary, exp_scope)) in
        spaces_to_test.into_iter().enumerate()
    {
        driver.set_space(
            dm_meta(ext, kind, total, h_cnt, b_cnt, boundary),
            page(mems, true),
        );
        inbound_v2::handle_envelope_with_timeout(
            &h.channels,
            WS,
            &bound,
            env_msg(
                &format!("ev_no_fab_{idx}"),
                ext,
                PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                ActorOrigin::SelfManual,
                "hi",
                false,
                now + idx as i64,
            ),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        let eval = h.eval_space(&conn, ext);
        assert_eq!(eval.scope, exp_scope, "scope for {ext}");
        let sp = h
            .env
            .store()
            .read(|r| spaces::find_as(r, WS, &conn, ext, Some("feishu")))
            .unwrap()
            .unwrap();
        assert_eq!(sp.bot_count, None, "must not fabricate bot_count for {ext}");
        if total.is_none() {
            assert_eq!(
                sp.member_count, 0,
                "must not fabricate member_count from None for {ext}"
            );
        }
        let v2 = h
            .env
            .store()
            .read(|r| space_v2::get_meta(r, &sp.id))
            .unwrap()
            .unwrap();
        assert_eq!(v2.external_boundary, exp_boundary, "boundary for {ext}");
        assert_eq!(
            sp.membership_verified_conn, None,
            "missing bot_count or Unknown boundary must not stamp verified_conn for {ext}"
        );
    }

    // Verified DM upgraded in `meta.kind` to `Group` (without `receives_membership_events`) must
    // NOT receive DM `verified_conn` relaxation.
    let oc_promoted = "oc_dm_promoted_grp_0000000000006";
    h.env
        .store()
        .write(|w| -> steve_channels::ChannelResult<()> {
            let _ = spaces::locate_or_create(
                w,
                &NewSpace {
                    ws: WS,
                    system_id: ext_ws::SYSTEM,
                    connection_id: &conn,
                    kind: steve_channels::channel::SpaceKind::Dm,
                    external_id: oc_promoted,
                    name: "",
                    member_count: 0,
                    bot_count: None,
                    has_external: false,
                    membership_verified_conn: None,
                    participation_mode: steve_types::ParticipationMode::Active,
                    platform: Some("feishu"),
                    now,
                },
            )?;
            Ok(())
        })
        .unwrap();
    let mut promoted_meta = dm_meta(
        oc_promoted,
        V2SpaceKind::Group,
        Some(1),
        Some(1),
        Some(0),
        ExternalBoundary::InternalOnly,
    );
    promoted_meta.name = "升级群".into();
    driver.set_space(
        promoted_meta,
        page(
            vec![human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Owner)],
            true,
        ),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_promoted_1",
            oc_promoted,
            PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
            ActorOrigin::SelfManual,
            "promoted",
            false,
            now + 20,
        ),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    eventually("promoted group background sync completes", || async {
        h.v2_meta(&conn, oc_promoted)
            .is_some_and(|m| m.members_complete)
    })
    .await;
    let promoted_sp = h
        .env
        .store()
        .read(|r| spaces::find_as(r, WS, &conn, oc_promoted, Some("feishu")))
        .unwrap()
        .unwrap();
    assert_eq!(
        promoted_sp.membership_verified_conn, None,
        "DM whose meta.kind became Group must not receive DM verified_conn relaxation"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_to_own_bot_dm_is_private_without_model_calls() {
    let h = Harness::new();
    h.seed_owner_and_peer_workspace_accounts();
    let now = h.channels.now();

    // Case A: `Mode::Bot` (`ext_ws::BOT_ADAPTER`) 1:1 DM with owner and explicit provider counts ->
    // `skipped_self_bots = 1`, `bot_count = Some(1) == own_bots = 1` -> `Private (OwnerOnly)`.
    let bot_fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    bot_fake.set_platform_code("feishu");
    let mut bot_caps = CapabilityProfile::FullBot.capabilities();
    bot_caps.audience = CapabilityState::available(AudienceSpec {
        can_list_spaces: true,
        can_list_members: true,
        reports_member_count: true,
        reports_external_boundary: true,
        receives_membership_events: false,
        cross_app_keys: Vec::new(),
    });
    bot_fake.set_capabilities(bot_caps);
    let bot_driver = Arc::new(ScriptedDmDriver::new(bot_fake.clone()));
    let (bot_conn, bot_bound) = h
        .create_registered_conn(ext_ws::BOT_ADAPTER, bot_driver.clone())
        .await;

    let oc_bot_dm = "oc_bot_dm_0000000000000000000001";
    bot_driver.set_space(
        dm_meta(
            oc_bot_dm,
            V2SpaceKind::Direct,
            Some(2),
            Some(1),
            Some(1),
            ExternalBoundary::InternalOnly,
        ),
        page(
            vec![
                human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member),
                bot_member(DEFAULT_BOT_ID, "Steve Bot"),
            ],
            true,
        ),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bot_bound,
        env_msg(
            "ev_bot_dm",
            oc_bot_dm,
            PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
            ActorOrigin::Peer,
            "hello bot",
            false,
            now,
        ),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    let eval_bot_dm = h.eval_space(&bot_conn, oc_bot_dm);
    assert_eq!(eval_bot_dm.scope, AudienceScope::Private);
    assert_eq!(eval_bot_dm.reason, AudienceReason::OwnerOnly);

    // Case B: `Mode::Own` (`ext_ws::ADAPTER`) 1:1 DM with Steve's own active bot sharing `space_identities`.
    let own_fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    own_fake.set_platform_code("feishu");
    own_fake.set_capabilities(feishu_openlark_caps(true));
    let own_driver = Arc::new(ScriptedDmDriver::new(own_fake.clone()));
    let (own_conn, own_bound) = h
        .create_registered_conn(ext_ws::ADAPTER, own_driver.clone())
        .await;

    let oc_own_bot_dm = "oc_own_bot_dm_000000000000000002";
    own_driver.set_space(
        dm_meta(
            oc_own_bot_dm,
            V2SpaceKind::Direct,
            Some(2),
            Some(1),
            Some(1),
            ExternalBoundary::InternalOnly,
        ),
        page(
            vec![
                human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member),
                bot_member(DEFAULT_BOT_ID, "Steve Bot"),
            ],
            true,
        ),
    );
    // Pre-create shared space with both `own_conn` and healthy `bot_conn` active in `space_identities`.
    h.env
        .store()
        .write(|w| -> steve_channels::ChannelResult<()> {
            let (sp, _) = spaces::locate_or_create(
                w,
                &NewSpace {
                    ws: WS,
                    system_id: ext_ws::SYSTEM,
                    connection_id: &own_conn,
                    kind: steve_channels::channel::SpaceKind::Dm,
                    external_id: oc_own_bot_dm,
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
            registration::see(w, WS, &sp.id, &bot_conn, Some("feishu"), now)?;
            Ok(())
        })
        .unwrap();

    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &own_bound,
        env_msg(
            "ev_own_bot_dm",
            oc_own_bot_dm,
            PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
            ActorOrigin::SelfManual,
            "ask own bot",
            false,
            now + 5,
        ),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    let eval_own_bot_dm = h.eval_space(&own_conn, oc_own_bot_dm);
    assert_eq!(eval_own_bot_dm.scope, AudienceScope::Private);
    assert_eq!(eval_own_bot_dm.reason, AudienceReason::OwnerOnly);

    h.env.gateway.prompts.lock().unwrap().clear();
    let check_bot = h
        .disclosure
        .check(
            &CheckCx {
                ws: WS.into(),
                actor: ME.into(),
                internal_skip: false,
                ..Default::default()
            },
            &eval_bot_dm.audience,
            "秘密内容",
            &private_knowledge(),
        )
        .await;
    assert_eq!(check_bot.verdict, Verdict::Pass);
    let check_own_bot = h
        .disclosure
        .check(
            &CheckCx {
                ws: WS.into(),
                actor: ME.into(),
                internal_skip: false,
                ..Default::default()
            },
            &eval_own_bot_dm.audience,
            "秘密内容",
            &private_knowledge(),
        )
        .await;
    assert_eq!(check_own_bot.verdict, Verdict::Pass);
    assert_eq!(h.count_check_model_calls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dm_and_group_fail_closed_when_can_list_members_is_false() {
    let h = Harness::new();
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake.set_platform_code("feishu");
    fake.set_capabilities(feishu_openlark_caps(false));
    let driver = Arc::new(ScriptedDmDriver::new(fake.clone()));
    let (conn, bound) = h
        .create_registered_conn(ext_ws::ADAPTER, driver.clone())
        .await;
    h.seed_owner_and_peer_workspace_accounts();
    let now = h.channels.now();

    let oc_self = "oc_nolist_self_00000000000000001";
    let oc_ce2a = "oc_nolist_ce2a_00000000000000002";
    let oc_ce2b = "oc_nolist_ce2b_00000000000000003";
    let oc_peer = "oc_nolist_peer_00000000000000004";
    let oc_group = "oc_nolist_grp_000000000000000005";

    driver.set_space(
        dm_meta(
            oc_self,
            V2SpaceKind::Direct,
            Some(1),
            Some(1),
            Some(0),
            ExternalBoundary::InternalOnly,
        ),
        page(vec![], false),
    );
    // Counterexample 2A: excluding-self human_member_count = Some(1), member_count = None, Unknown.
    driver.set_space(
        dm_meta(
            oc_ce2a,
            V2SpaceKind::Direct,
            None,
            Some(1),
            Some(0),
            ExternalBoundary::Unknown,
        ),
        page(vec![], false),
    );
    // Counterexample 2B: `PrincipalKind::Unknown` sender (`id = "unknown"`) with h=2, InternalOnly.
    driver.set_space(
        dm_meta(
            oc_ce2b,
            V2SpaceKind::Direct,
            Some(2),
            Some(2),
            Some(0),
            ExternalBoundary::InternalOnly,
        ),
        page(vec![], false),
    );
    driver.set_space(
        dm_meta(
            oc_peer,
            V2SpaceKind::Direct,
            Some(2),
            Some(2),
            Some(0),
            ExternalBoundary::InternalOnly,
        ),
        page(vec![], false),
    );
    let mut grp_meta = dm_meta(
        oc_group,
        V2SpaceKind::Group,
        Some(1),
        Some(1),
        Some(0),
        ExternalBoundary::InternalOnly,
    );
    grp_meta.name = "无成员接口群".into();
    driver.set_space(grp_meta, page(vec![], false));

    for (ev, ext) in [
        ("ev_nl_self", oc_self),
        ("ev_nl_ce2a", oc_ce2a),
        ("ev_nl_peer_1", oc_peer),
        ("ev_nl_grp", oc_group),
    ] {
        inbound_v2::handle_envelope_with_timeout(
            &h.channels,
            WS,
            &bound,
            env_msg(
                ev,
                ext,
                PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                ActorOrigin::SelfManual,
                "without list_members",
                false,
                now,
            ),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    }
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_nl_peer_2",
            oc_peer,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "peer reply",
            false,
            now + 10,
        ),
        Duration::from_secs(2),
    )
    .await
    .unwrap();

    // Counterexample 2B: owner speaks, then an unidentifiable `PrincipalKind::Unknown` peer speaks.
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_nl_ce2b_1",
            oc_ce2b,
            PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
            ActorOrigin::SelfManual,
            "owner msg",
            false,
            now + 20,
        ),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_nl_ce2b_2",
            oc_ce2b,
            PrincipalRef {
                id: PrincipalId::from("unknown"),
                kind: PrincipalKind::Unknown,
                display_name: None,
                name_source: None,
                avatar_url: None,
                avatar_asset_id: None,
                is_external: false,
                cross_app_keys: Vec::new(),
            },
            ActorOrigin::Peer,
            "unknown peer msg",
            false,
            now + 30,
        ),
        Duration::from_secs(2),
    )
    .await
    .unwrap();

    for ext in [oc_self, oc_ce2a, oc_ce2b, oc_peer, oc_group] {
        let eval = h.eval_space(&conn, ext);
        assert_eq!(eval.scope, AudienceScope::SpaceOnly, "scope for {ext}");
        assert_eq!(
            eval.reason,
            AudienceReason::MembersIncomplete,
            "reason for {ext}"
        );
        assert_eq!(driver.list_members_calls(ext), 0);
        assert_eq!(driver.get_space_calls(ext), 1);
        let sp = h
            .env
            .store()
            .read(|r| spaces::find_as(r, WS, &conn, ext, Some("feishu")))
            .unwrap()
            .unwrap();
        let v2 = h
            .env
            .store()
            .read(|r| space_v2::get_meta(r, &sp.id))
            .unwrap();
        assert_eq!(
            sp.membership_verified_conn, None,
            "must remain unverified without list_members for {ext}"
        );
        assert!(
            v2.as_ref().is_none_or(
                |m| !m.members_complete && m.external_boundary == ExternalBoundary::Unknown
            ),
            "must remain unverified without list_members for {ext}: {v2:?}"
        );
    }
    // Verify `PrincipalKind::Unknown` inbound sender did NOT create a placeholder `space_members` row.
    let ce2b_people = h
        .env
        .store()
        .read(|r| -> steve_channels::ChannelResult<_> {
            let sp = spaces::find_as(r, WS, &conn, oc_ce2b, Some("feishu"))?.unwrap();
            Ok(steve_store::channel_spaces::members::people(r, &sp.id)?)
        })
        .unwrap();
    assert_eq!(
        ce2b_people.len(),
        1,
        "PrincipalKind::Unknown sender must not insert a placeholder member row"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_live_command_recovers_unverified_dm_membership() {
    let h = Harness::new();
    let bot_fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    bot_fake.set_platform_code("feishu");
    let mut bot_caps = CapabilityProfile::FullBot.capabilities();
    bot_caps.audience = CapabilityState::available(AudienceSpec {
        can_list_spaces: true,
        can_list_members: false,
        reports_member_count: true,
        reports_external_boundary: true,
        receives_membership_events: false,
        cross_app_keys: Vec::new(),
    });
    bot_fake.set_capabilities(bot_caps);
    let bot_driver = Arc::new(ScriptedDmDriver::new(bot_fake.clone()));
    let (bot_conn, bot_bound) = h
        .create_registered_conn(ext_ws::BOT_ADAPTER, bot_driver.clone())
        .await;

    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake.set_platform_code("feishu");
    fake.set_capabilities(feishu_openlark_caps(true));
    let driver = Arc::new(ScriptedDmDriver::new(fake.clone()));
    let (conn, bound) = h
        .create_registered_conn(ext_ws::ADAPTER, driver.clone())
        .await;
    h.seed_owner_and_peer_workspace_accounts();
    let now = h.channels.now();
    h.env
        .store()
        .write(|w| {
            spaces::ensure_channel_settings(w, WS, &conn, steve_channels::spaces::Mode::Own, now)
        })
        .expect("ensure own channel_settings");
    steve_store::testkit::channels::seed::connections::set_channel_trigger(
        h.env.store(),
        &json!({"on":true,"words":["/a"],"where":["*"],"who":["*"],"reply":"thread","mark":true})
            .to_string(),
        &conn,
    )
    .expect("enable /a trigger");

    let oc_plain = "oc_dup_plain_dm_0000000000000001";
    let oc_hist = "oc_dup_hist_dm_00000000000000002";
    let oc_dup = "oc_dup_cmd_dm_000000000000000003";
    for ext in [oc_plain, oc_dup] {
        let meta = dm_meta(
            ext,
            V2SpaceKind::Direct,
            Some(2),
            Some(1),
            Some(1),
            ExternalBoundary::InternalOnly,
        );
        bot_driver.set_space(meta.clone(), page(vec![], false));
        driver.set_space(
            meta,
            page(
                vec![
                    human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member),
                    bot_member(DEFAULT_BOT_ID, "Steve Bot"),
                ],
                true,
            ),
        );
        h.env
            .store()
            .write(|w| -> steve_channels::ChannelResult<()> {
                let (sp, _) = spaces::locate_or_create(
                    w,
                    &NewSpace {
                        ws: WS,
                        system_id: ext_ws::SYSTEM,
                        connection_id: &conn,
                        kind: steve_channels::channel::SpaceKind::Dm,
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
                registration::see(w, WS, &sp.id, &bot_conn, Some("feishu"), now)?;
                Ok(())
            })
            .unwrap();
    }
    driver.set_space(
        dm_meta(
            oc_hist,
            V2SpaceKind::Direct,
            Some(1),
            Some(1),
            Some(0),
            ExternalBoundary::InternalOnly,
        ),
        page(
            vec![human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member)],
            true,
        ),
    );

    // 1. Live duplicate of an ordinary non-command message stored first by sibling `bot_conn`
    //    must NOT run `list_members` (`[B3]`).
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bot_bound,
        env_msg(
            "dup_plain_1",
            oc_plain,
            PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
            ActorOrigin::Peer,
            "just a normal message",
            false,
            now,
        ),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "dup_plain_1",
            oc_plain,
            PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
            ActorOrigin::SelfManual,
            "just a normal message",
            false,
            now + 10,
        ),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert_eq!(
        driver.list_members_calls(oc_plain),
        0,
        "non-command duplicate live delivery must not trigger member sync"
    );

    // 2. Historical/backfilled `/a` command cannot authorize a personal trigger (`m.history` set),
    //    so its duplicate live arrival must also NOT run `list_members`.
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "dup_hist_1",
            oc_hist,
            PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
            ActorOrigin::SelfManual,
            "/a historical",
            true,
            now,
        ),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "dup_hist_1",
            oc_hist,
            PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
            ActorOrigin::SelfManual,
            "/a historical",
            false,
            now + 20,
        ),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert_eq!(
        driver.list_members_calls(oc_hist),
        0,
        "historical backfilled /a duplicate is not a pending command"
    );

    // 3. Live `/a` command first stored by sibling `bot_conn` (`m.history IS NULL`, space still
    //    unverified because `bot_conn` lacks `can_list_members`), then received on `own_conn` as a
    //    duplicate -> `has_pending_dm_command == true` triggers `list_members` once and resolves
    //    `Private (OwnerOnly)`.
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bot_bound,
        env_msg(
            "dup_cmd_1",
            oc_dup,
            PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
            ActorOrigin::Peer,
            "/a ping",
            false,
            now + 30,
        ),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert_eq!(driver.list_members_calls(oc_dup), 0);
    assert_eq!(
        h.eval_space(&conn, oc_dup).reason,
        AudienceReason::MembersIncomplete
    );

    let dup_out = inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "dup_cmd_1",
            oc_dup,
            PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
            ActorOrigin::SelfManual,
            "/a ping",
            false,
            now + 50,
        ),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert!(matches!(
        dup_out,
        InboundV2Outcome::StoredMessage {
            duplicate: true,
            ..
        }
    ));
    assert_eq!(driver.list_members_calls(oc_dup), 1);
    let eval_dup = h.eval_space(&conn, oc_dup);
    assert_eq!(eval_dup.scope, AudienceScope::Private);
    assert_eq!(eval_dup.reason, AudienceReason::OwnerOnly);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fail_closed_dm_matrix_boundary_recovery_and_group_unchanged() {
    let h = Harness::new();
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake.set_platform_code("feishu");
    fake.set_capabilities(feishu_openlark_caps(true));
    let driver = Arc::new(ScriptedDmDriver::new(fake.clone()));
    let (conn, bound) = h
        .create_registered_conn(ext_ws::ADAPTER, driver.clone())
        .await;
    h.seed_owner_and_peer_workspace_accounts();
    let now = h.channels.now();

    let non_ws_id = "u_non_ws_peer_1";
    let ext_id = "u_external_peer_1";
    let foreign_bot_id = "bot_third_party_1";

    let mut ext_principal = PrincipalRef::human(ext_id, "ExternalGuest");
    ext_principal.is_external = true;

    let cases: Vec<(
        &str,
        SpaceMetadata,
        MemberListPage,
        AudienceScope,
        AudienceReason,
    )> = vec![
        (
            "oc_fc_incomplete_list_0000000001",
            dm_meta(
                "oc_fc_incomplete_list_0000000001",
                V2SpaceKind::Direct,
                Some(1),
                Some(1),
                Some(0),
                ExternalBoundary::InternalOnly,
            ),
            page(
                vec![human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member)],
                false,
            ),
            AudienceScope::SpaceOnly,
            AudienceReason::MembersIncomplete,
        ),
        (
            "oc_fc_short_humans_0000000000002",
            dm_meta(
                "oc_fc_short_humans_0000000000002",
                V2SpaceKind::Direct,
                Some(2),
                Some(2),
                Some(0),
                ExternalBoundary::InternalOnly,
            ),
            page(
                vec![human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member)],
                true,
            ),
            AudienceScope::SpaceOnly,
            AudienceReason::MembersIncomplete,
        ),
        (
            "oc_fc_short_total_00000000000003",
            dm_meta(
                "oc_fc_short_total_00000000000003",
                V2SpaceKind::Direct,
                Some(2),
                None,
                None,
                ExternalBoundary::InternalOnly,
            ),
            page(
                vec![human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member)],
                true,
            ),
            AudienceScope::SpaceOnly,
            AudienceReason::MembersIncomplete,
        ),
        (
            "oc_fc_direct_unk_omit_0000000004",
            dm_meta(
                "oc_fc_direct_unk_omit_0000000004",
                V2SpaceKind::Direct,
                None,
                None,
                None,
                ExternalBoundary::Unknown,
            ),
            page(
                vec![human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member)],
                true,
            ),
            AudienceScope::SpaceOnly,
            AudienceReason::BotCountUnknown,
        ),
        (
            "oc_fc_non_ws_peer_00000000000005",
            dm_meta(
                "oc_fc_non_ws_peer_00000000000005",
                V2SpaceKind::Direct,
                Some(2),
                Some(2),
                Some(0),
                ExternalBoundary::InternalOnly,
            ),
            page(
                vec![
                    human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member),
                    human_member(non_ws_id, "Contractor", MemberRole::Member),
                ],
                true,
            ),
            AudienceScope::SpaceOnly,
            AudienceReason::NonWorkspaceMember,
        ),
        (
            "oc_fc_external_peer_000000000006",
            dm_meta(
                "oc_fc_external_peer_000000000006",
                V2SpaceKind::Direct,
                Some(2),
                Some(2),
                Some(0),
                ExternalBoundary::Unknown,
            ),
            page(
                vec![
                    human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member),
                    SpaceMember {
                        principal: ext_principal,
                        role: MemberRole::Guest,
                        joined_at: None,
                    },
                ],
                true,
            ),
            AudienceScope::SpaceOnly,
            AudienceReason::HasExternal,
        ),
        (
            "oc_fc_foreign_bot_00000000000007",
            dm_meta(
                "oc_fc_foreign_bot_00000000000007",
                V2SpaceKind::Direct,
                Some(2),
                Some(1),
                Some(1),
                ExternalBoundary::InternalOnly,
            ),
            page(
                vec![
                    human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member),
                    bot_member(foreign_bot_id, "OtherBot"),
                ],
                true,
            ),
            AudienceScope::SpaceOnly,
            AudienceReason::ForeignBotPresent,
        ),
        // [SF1] Third-party bot carrying Admin/Owner role MUST stay classified as `role = "bot"`.
        (
            "oc_fc_admin_bot_000000000000007b",
            dm_meta(
                "oc_fc_admin_bot_000000000000007b",
                V2SpaceKind::Direct,
                Some(2),
                Some(1),
                Some(1),
                ExternalBoundary::InternalOnly,
            ),
            page(
                vec![
                    human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member),
                    SpaceMember {
                        role: MemberRole::Admin,
                        ..bot_member("bot_admin_role_1", "AdminBot")
                    },
                ],
                true,
            ),
            AudienceScope::SpaceOnly,
            AudienceReason::ForeignBotPresent,
        ),
        (
            "oc_fc_owner_bot_000000000000007c",
            dm_meta(
                "oc_fc_owner_bot_000000000000007c",
                V2SpaceKind::Direct,
                Some(2),
                Some(1),
                Some(1),
                ExternalBoundary::InternalOnly,
            ),
            page(
                vec![
                    human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member),
                    SpaceMember {
                        role: MemberRole::Owner,
                        ..bot_member("bot_owner_role_1", "OwnerBot")
                    },
                ],
                true,
            ),
            AudienceScope::SpaceOnly,
            AudienceReason::ForeignBotPresent,
        ),
        (
            "oc_fc_unidentifiable_00000000008",
            dm_meta(
                "oc_fc_unidentifiable_00000000008",
                V2SpaceKind::Direct,
                None,
                None,
                None,
                ExternalBoundary::InternalOnly,
            ),
            page(
                vec![
                    human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member),
                    SpaceMember {
                        principal: PrincipalRef {
                            id: PrincipalId::from("unknown"),
                            kind: PrincipalKind::Unknown,
                            display_name: None,
                            name_source: None,
                            avatar_url: None,
                            avatar_asset_id: None,
                            is_external: false,
                            cross_app_keys: Vec::new(),
                        },
                        role: MemberRole::Member,
                        joined_at: None,
                    },
                ],
                true,
            ),
            AudienceScope::SpaceOnly,
            AudienceReason::MembersIncomplete,
        ),
        (
            "oc_fc_group_omit_bot_00000000009",
            SpaceMetadata {
                name: "未知机器人群".into(),
                ..dm_meta(
                    "oc_fc_group_omit_bot_00000000009",
                    V2SpaceKind::Group,
                    Some(1),
                    Some(1),
                    None,
                    ExternalBoundary::InternalOnly,
                )
            },
            page(
                vec![human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Owner)],
                true,
            ),
            AudienceScope::SpaceOnly,
            AudienceReason::BotCountUnknown,
        ),
    ];

    for (idx, (ext, meta, pg, exp_scope, exp_reason)) in cases.into_iter().enumerate() {
        let is_group_case = !matches!(meta.kind, V2SpaceKind::Direct | V2SpaceKind::SelfNote);
        driver.set_space(meta, pg);
        inbound_v2::handle_envelope_with_timeout(
            &h.channels,
            WS,
            &bound,
            env_msg(
                &format!("ev_fc_{idx}"),
                ext,
                PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                ActorOrigin::SelfManual,
                "check fail closed",
                false,
                now + idx as i64,
            ),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        if is_group_case {
            eventually(
                &format!("off-loop group member sync settles for {ext}"),
                || async {
                    let e = h.eval_space(&conn, ext);
                    e.scope == exp_scope && e.reason == exp_reason
                },
            )
            .await;
        }
        let eval = h.eval_space(&conn, ext);
        assert_eq!(eval.scope, exp_scope, "scope for {ext}");
        assert_eq!(eval.reason, exp_reason, "reason for {ext}");
    }

    // Group must keep `bot_count = None` rather than deriving 0 from snapshot.
    let grp_row = h
        .env
        .store()
        .read(|r| {
            spaces::find_as(
                r,
                WS,
                &conn,
                "oc_fc_group_omit_bot_00000000009",
                Some("feishu"),
            )
        })
        .unwrap()
        .unwrap();
    assert_eq!(grp_row.bot_count, None);

    // [SF2] Two human accounts sharing the same `party_id` deduplicate to 1 human in
    // `reconcile_v2_member_snapshot`, matching `disclosure.rs` (`1 < reported 2` -> incomplete).
    let oc_same_party = "oc_fc_same_party_000000000000011";
    let alt_owner_id = "u_owner_second_account_1";
    let realm = bound.effective_hello().realm.clone();
    let alt_handle = format!("{realm}:id:{alt_owner_id}");
    h.env
        .store()
        .write(|w| -> steve_channels::ChannelResult<()> {
            let owner_party = steve_modules::contacts::service::ensure_base(w, &caller(WS, ME))
                .expect("owner base party");
            steve_store::Accounts(w).insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: ext_ws::SYSTEM.into(),
                    family: ext_ws::SYSTEM.into(),
                    party_id: owner_party.id,
                    kind: "personal".into(),
                    handle: alt_handle,
                    handle_display: "Owner Alt".into(),
                    display_name: "Owner Alt".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "sync".into(),
                    source_label: String::new(),
                },
            )?;
            Ok(())
        })
        .unwrap();
    driver.set_space(
        dm_meta(
            oc_same_party,
            V2SpaceKind::Direct,
            Some(2),
            Some(2),
            Some(0),
            ExternalBoundary::InternalOnly,
        ),
        page(
            vec![
                human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member),
                human_member(alt_owner_id, "Owner Alt", MemberRole::Member),
            ],
            true,
        ),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_same_party_1",
            oc_same_party,
            PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
            ActorOrigin::SelfManual,
            "same party check",
            false,
            now + 95,
        ),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    let eval_same_party = h.eval_space(&conn, oc_same_party);
    assert_eq!(eval_same_party.scope, AudienceScope::SpaceOnly);
    assert_eq!(eval_same_party.reason, AudienceReason::MembersIncomplete);
    let sp_same_party = h
        .env
        .store()
        .read(|r| spaces::find_as(r, WS, &conn, oc_same_party, Some("feishu")))
        .unwrap()
        .unwrap();
    assert!(
        !h.env
            .store()
            .read(|r| space_v2::get_meta(r, &sp_same_party.id))
            .unwrap()
            .unwrap()
            .members_complete,
        "two accounts for one party_id must not pass humans_consistent against reported_humans = 2"
    );

    // Boundary recovery (`Unknown` -> `InternalOnly` via `SpaceUpdated`): promotes peer DM to `Workspace`.
    let oc_recover = "oc_fc_recover_peer_0000000000010";
    let peer_list = page(
        vec![
            human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Member),
            human_member(DEFAULT_PEER_ID, "Ada", MemberRole::Member),
        ],
        true,
    );
    driver.set_space(
        dm_meta(
            oc_recover,
            V2SpaceKind::Direct,
            Some(2),
            Some(2),
            Some(0),
            ExternalBoundary::Unknown,
        ),
        peer_list.clone(),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_rec_1",
            oc_recover,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "unknown boundary at first",
            false,
            now + 100,
        ),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert_eq!(
        h.eval_space(&conn, oc_recover).reason,
        AudienceReason::MembershipUnverified
    );

    // Switch driver to `InternalOnly` and emit `SpaceUpdated(ExternalBoundaryChanged)`.
    let recovered_meta = dm_meta(
        oc_recover,
        V2SpaceKind::Direct,
        Some(2),
        Some(2),
        Some(0),
        ExternalBoundary::InternalOnly,
    );
    driver.set_space(recovered_meta.clone(), peer_list);
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("ev_rec_upd"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 110),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 110),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_recover),
                change: SpaceChangeKind::ExternalBoundaryChanged,
                metadata: Some(recovered_meta),
            }),
        },
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    let eval_recovered = h.eval_space(&conn, oc_recover);
    assert_eq!(eval_recovered.scope, AudienceScope::Workspace);
    assert_eq!(eval_recovered.reason, AudienceReason::WorkspaceComplete);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn member_sync_offloop_prevents_hol_bounds_dm_wait_and_cools_down() {
    use steve_channels::v2_session::{
        V2_CALL_TIMEOUT, V2_MEMBER_SYNC_CONCURRENCY, V2_MEMBER_SYNC_FAILURE_COOLDOWN,
        V2_MEMBER_SYNC_INLINE_WAIT,
    };

    assert!(
        V2_MEMBER_SYNC_FAILURE_COOLDOWN >= Duration::from_secs(10 * 60),
        "member sync failure cooldown must be significantly longer than 60s"
    );
    assert!(
        V2_MEMBER_SYNC_INLINE_WAIT <= Duration::from_secs(2),
        "DM inline wait budget must stay <= 2s"
    );

    let h = Harness::new();
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake.set_platform_code("feishu");
    let mut caps = feishu_openlark_caps(true);
    caps.audience = CapabilityState::available(AudienceSpec {
        can_list_spaces: true,
        can_list_members: true,
        reports_member_count: true,
        reports_external_boundary: true,
        receives_membership_events: true,
        cross_app_keys: Vec::new(),
    });
    fake.set_capabilities(caps);
    let driver = Arc::new(ScriptedDmDriver::new(fake.clone()));
    let (conn, bound) = h
        .create_registered_conn(ext_ws::ADAPTER, driver.clone())
        .await;
    h.seed_owner_and_peer_workspace_accounts();
    let now = h.channels.now();

    let two_members = vec![
        human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Owner),
        human_member(DEFAULT_PEER_ID, "Ada", MemberRole::Member),
    ];
    let mk_group_meta = |ext: &str, name: &str| SpaceMetadata {
        space_id: RemoteSpaceId::from(ext),
        kind: V2SpaceKind::Group,
        name: name.to_owned(),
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
    };

    // 1. Named group with hanging `list_members` (15 s `V2_CALL_TIMEOUT`):
    //    - NEVER blocks the serial inbound loop (`handle_ms` << `INBOUND_SLOW_HANDLE_MS`).
    //    - Next message in another space is delayed 0 ms.
    //    - Duplicate message in the same group while sync is in flight spawns zero extra RPCs.
    let oc_big = "oc_offloop_big_group_00000000001";
    let oc_other = "oc_offloop_other_group_000000002";
    driver.set_space(
        mk_group_meta(oc_big, "大群卡顿测试"),
        page(two_members.clone(), true),
    );
    driver.set_space(
        mk_group_meta(oc_other, "另一正常群"),
        page(two_members.clone(), true),
    );
    // Pre-seed as named unverified groups via backfill (same state as existing production groups
    // when gateway upgrades to enable `chat_members.v1`).
    for (ev_id, ext) in [("ev_seed_big", oc_big), ("ev_seed_other", oc_other)] {
        inbound_v2::handle_envelope_with_timeout(
            &h.channels,
            WS,
            &bound,
            env_msg(
                ev_id,
                ext,
                PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                ActorOrigin::Peer,
                "seed",
                true,
                now - 1_000,
            ),
            V2_CALL_TIMEOUT,
        )
        .await
        .unwrap();
    }
    assert_eq!(driver.list_members_calls(oc_big), 0);

    let big_entered = Arc::new(tokio::sync::Notify::new());
    let big_release = Arc::new(tokio::sync::Notify::new());
    driver.set_list_members_barrier(oc_big, big_entered.clone(), big_release.clone());
    let wait_big = big_entered.notified();
    tokio::pin!(wait_big);
    wait_big.as_mut().enable();

    let t_big = Instant::now();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_big_live_1",
            oc_big,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "hello from big group",
            false,
            now,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    let big_ms = t_big.elapsed().as_millis();
    // The barrier is still held (would stall for `V2_CALL_TIMEOUT = 15s` if awaited inline),
    // so returning strictly below `INBOUND_SLOW_HANDLE_MS` deterministically proves off-loop.
    assert!(
        big_ms < u128::from(inbound_v2::INBOUND_SLOW_HANDLE_MS),
        "named group member sync stalled live inbound loop: {big_ms}ms"
    );
    // Still fail-closed (`SpaceOnly`) until background sync completes.
    assert_eq!(h.eval_space(&conn, oc_big).scope, AudienceScope::SpaceOnly);

    // Next message in another space executes immediately without HOL blocking while `oc_big`
    // remains parked on its barrier.
    let t_other = Instant::now();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_other_live_1",
            oc_other,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "hello other group",
            false,
            now + 10,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    let other_ms = t_other.elapsed().as_millis();
    assert!(
        other_ms < u128::from(inbound_v2::INBOUND_SLOW_HANDLE_MS),
        "message in another space was delayed by hanging group member sync: {other_ms}ms"
    );

    tokio::time::timeout(Duration::from_secs(5), wait_big)
        .await
        .expect("background list_members should enter barrier");
    assert_eq!(driver.list_members_calls(oc_big), 1);

    // Second live message to the same group while sync is in flight: off-loop, 0 duplicate RPCs.
    let t_big_dup = Instant::now();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_big_live_2",
            oc_big,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "second msg while syncing",
            false,
            now + 20,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert!(t_big_dup.elapsed() < Duration::from_millis(inbound_v2::INBOUND_SLOW_HANDLE_MS));
    tokio::task::yield_now().await;
    assert_eq!(
        driver.list_members_calls(oc_big),
        1,
        "in-flight group sync must not spawn duplicate list_members calls"
    );

    // Release barrier -> background sync completes and persists `members_complete = true`.
    driver.clear_list_members_barrier(oc_big);
    big_release.notify_waiters();
    steve_runtime::testkit::eventually("big group background member sync completes", || async {
        h.eval_space(&conn, oc_big).scope == AudienceScope::Workspace
    })
    .await;
    assert_eq!(driver.list_members_calls(oc_big), 1);

    // 2. Incomplete group sync enters cooldown; repeated live messages skip `list_members`,
    //    and `SpaceUpdated(MetadataChanged)` clears cooldown (also running off-loop!).
    let oc_inc = "oc_offloop_incomplete_grp_000003";
    driver.set_space(
        mk_group_meta(oc_inc, "拉取不完整群"),
        page(two_members.clone(), false),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_inc_1",
            oc_inc,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "first incomplete",
            false,
            now + 30,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    steve_runtime::testkit::eventually("incomplete group first sync persists metadata", || async {
        driver.completed_list_members(oc_inc) == 1
            && driver.active_list_members() == 0
            && h.v2_meta(&conn, oc_inc)
                .is_some_and(|m| !m.members_complete && m.bot_member_count == Some(0))
    })
    .await;
    for idx in 2..=4 {
        inbound_v2::handle_envelope_with_timeout(
            &h.channels,
            WS,
            &bound,
            env_msg(
                &format!("ev_inc_{idx}"),
                oc_inc,
                PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                ActorOrigin::Peer,
                "repeat during cooldown",
                false,
                now + 30 + idx,
            ),
            V2_CALL_TIMEOUT,
        )
        .await
        .unwrap();
    }
    tokio::task::yield_now().await;
    assert_eq!(
        driver.list_members_calls(oc_inc),
        1,
        "incomplete group sync must cool down instead of retrying on subsequent messages"
    );
    assert_eq!(h.eval_space(&conn, oc_inc).scope, AudienceScope::SpaceOnly);

    // Switch driver to complete and emit `SpaceUpdated(MetadataChanged)` -> clears cooldown and
    // verifies asynchronously without blocking the loop.
    driver.set_space(
        mk_group_meta(oc_inc, "拉取不完整群"),
        page(two_members.clone(), true),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("ev_inc_meta_upd"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 40),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 40),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_inc),
                change: SpaceChangeKind::MetadataChanged,
                metadata: None,
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    steve_runtime::testkit::eventually("group sync recovers after MetadataChanged", || async {
        h.eval_space(&conn, oc_inc).scope == AudienceScope::Workspace
    })
    .await;
    assert_eq!(driver.list_members_calls(oc_inc), 2);

    // 3. Global group concurrency cap (4) drops excess spawns pre-spawn without cooldown AND
    //    does NOT starve an urgent 1:1 DM member sync on its separate pool.
    steve_runtime::testkit::eventually("prior syncs drained before cap test", || async {
        driver.active_list_members() == 0
    })
    .await;
    driver.reset_peak_list_members();
    let cap_entered = Arc::new(tokio::sync::Notify::new());
    let cap_release = Arc::new(tokio::sync::Notify::new());
    let total_groups = V2_MEMBER_SYNC_CONCURRENCY + 2;
    let mut cap_exts = Vec::with_capacity(total_groups);
    for idx in 0..total_groups {
        let ext = format!("oc_offloop_cap_grp_{idx:012}");
        driver.set_space(
            mk_group_meta(&ext, &format!("并发同步群{idx}")),
            page(two_members.clone(), true),
        );
        driver.set_list_members_barrier(&ext, cap_entered.clone(), cap_release.clone());
        cap_exts.push(ext);
    }
    let t_burst = Instant::now();
    for (idx, ext) in cap_exts.iter().enumerate() {
        inbound_v2::handle_envelope_with_timeout(
            &h.channels,
            WS,
            &bound,
            env_msg(
                &format!("ev_cap_sync_a_{idx}"),
                ext,
                PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                ActorOrigin::Peer,
                "burst",
                false,
                now + 100 + idx as i64,
            ),
            V2_CALL_TIMEOUT,
        )
        .await
        .unwrap();
    }
    assert!(t_burst.elapsed() < Duration::from_millis(inbound_v2::INBOUND_SLOW_HANDLE_MS));
    steve_runtime::testkit::eventually("group member sync concurrency cap saturated", || async {
        driver.active_list_members() == V2_MEMBER_SYNC_CONCURRENCY
    })
    .await;
    tokio::task::yield_now().await;
    assert_eq!(
        driver.peak_list_members(),
        V2_MEMBER_SYNC_CONCURRENCY,
        "peak concurrent group list_members must equal V2_MEMBER_SYNC_CONCURRENCY"
    );
    let started: usize = cap_exts
        .iter()
        .map(|ext| driver.list_members_calls(ext))
        .sum();
    assert_eq!(started, V2_MEMBER_SYNC_CONCURRENCY);

    // While all 4 group slots are stuck, a fast DM STILL verifies immediately!
    let oc_fast_dm = "oc_offloop_fast_dm_0000000000009";
    driver.set_space(
        dm_meta(
            oc_fast_dm,
            V2SpaceKind::Direct,
            Some(2),
            Some(2),
            Some(0),
            ExternalBoundary::InternalOnly,
        ),
        page(two_members.clone(), true),
    );
    let t_fast_dm = Instant::now();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_fast_dm_under_cap",
            oc_fast_dm,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "urgent dm",
            false,
            now + 150,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert!(t_fast_dm.elapsed() < Duration::from_millis(inbound_v2::INBOUND_SLOW_HANDLE_MS));
    assert_eq!(
        h.eval_space(&conn, oc_fast_dm).scope,
        AudienceScope::Workspace,
        "saturated group member sync pool must not starve DM audience verification"
    );

    for ext in &cap_exts {
        driver.clear_list_members_barrier(ext);
    }
    cap_release.notify_waiters();
    steve_runtime::testkit::eventually("initial 4 capped groups verified", || async {
        driver.active_list_members() == 0
            && cap_exts
                .iter()
                .filter(|ext| h.eval_space(&conn, ext).scope == AudienceScope::Workspace)
                .count()
                == V2_MEMBER_SYNC_CONCURRENCY
    })
    .await;
    // Re-trigger any deferred groups via `eventually` so scheduler lag between `store.write`
    // commit and `MemberSyncGuard` permit drop can never flake into a stray `DeferredCap`.
    let retry_seq = Arc::new(AtomicUsize::new(0));
    steve_runtime::testkit::eventually("all 6 capped groups eventually verified", || {
        let retry_seq = Arc::clone(&retry_seq);
        let cap_exts = &cap_exts;
        let bound = &bound;
        let conn = &conn;
        let h = &h;
        async move {
            let mut all_done = true;
            for (idx, ext) in cap_exts.iter().enumerate() {
                if h.eval_space(conn, ext).scope != AudienceScope::Workspace {
                    all_done = false;
                    let seq = retry_seq.fetch_add(1, Ordering::SeqCst);
                    inbound_v2::handle_envelope_with_timeout(
                        &h.channels,
                        WS,
                        bound,
                        env_msg(
                            &format!("ev_cap_sync_b_{idx}_{seq}"),
                            ext,
                            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                            ActorOrigin::Peer,
                            "follow up deferred",
                            false,
                            now + 200 + seq as i64,
                        ),
                        V2_CALL_TIMEOUT,
                    )
                    .await
                    .unwrap();
                }
            }
            all_done
        }
    })
    .await;

    // 4. Slow/hanging DM `list_members` (15 s `V2_CALL_TIMEOUT`):
    //    - First message waits at most `V2_MEMBER_SYNC_INLINE_WAIT` (2 s), NOT 15 s, and stays
    //      strictly fail-closed (`SpaceOnly`) while the single-flight task continues off-loop.
    //    - Follow-up message (`MemberSyncTicket::Follow`) sees 0 ms remaining budget and returns
    //      immediately without another 2 s stall or duplicate `list_members` call.
    //    - Once the background sync finishes, the DM automatically reaches `Workspace`.
    let oc_slow_dm = "oc_offloop_slow_dm_0000000000010";
    driver.set_space(
        dm_meta(
            oc_slow_dm,
            V2SpaceKind::Direct,
            Some(2),
            Some(2),
            Some(0),
            ExternalBoundary::InternalOnly,
        ),
        page(two_members.clone(), true),
    );
    let dm_entered = Arc::new(tokio::sync::Notify::new());
    let dm_release = Arc::new(tokio::sync::Notify::new());
    driver.set_list_members_barrier(oc_slow_dm, dm_entered.clone(), dm_release.clone());

    let t_dm1 = Instant::now();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_slow_dm_1",
            oc_slow_dm,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "first slow dm",
            false,
            now + 300,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    let dm1_ms = t_dm1.elapsed().as_millis();
    assert!(
        (1_500..u128::from(inbound_v2::INBOUND_SLOW_HANDLE_MS)).contains(&dm1_ms)
            && dm1_ms < V2_CALL_TIMEOUT.as_millis(),
        "DM inline wait must respect ~2s budget (not 15s call_timeout): {dm1_ms}ms"
    );
    assert_eq!(
        h.eval_space(&conn, oc_slow_dm).scope,
        AudienceScope::SpaceOnly,
        "slow DM must fail closed while background sync is still running"
    );
    assert_eq!(driver.list_members_calls(oc_slow_dm), 1);

    let t_dm2 = Instant::now();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_slow_dm_2",
            oc_slow_dm,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "follow up while dm still syncing",
            false,
            now + 310,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    let dm2_ms = t_dm2.elapsed().as_millis();
    assert!(
        dm2_ms < V2_MEMBER_SYNC_INLINE_WAIT.as_millis(),
        "DM Follow ticket after leader budget expired must not wait a full inline budget again: {dm2_ms}ms"
    );
    assert_eq!(
        driver.list_members_calls(oc_slow_dm),
        1,
        "DM Follow must coalesce with in-flight background sync"
    );
    assert_eq!(
        h.eval_space(&conn, oc_slow_dm).scope,
        AudienceScope::SpaceOnly
    );

    println!(
        "MEASURE group_handle_ms={big_ms} other_space_ms={other_ms} dm_first_ms={dm1_ms} dm_follow_ms={dm2_ms} slow_threshold_ms={}",
        inbound_v2::INBOUND_SLOW_HANDLE_MS
    );

    driver.clear_list_members_barrier(oc_slow_dm);
    dm_release.notify_waiters();
    steve_runtime::testkit::eventually("slow DM background sync finishes and verifies", || async {
        h.eval_space(&conn, oc_slow_dm).scope == AudienceScope::Workspace
    })
    .await;
    assert_eq!(driver.list_members_calls(oc_slow_dm), 1);

    // 5. Dropping `Channels` immediately cancels an in-flight background `list_members` RPC
    //    (WeakChannels does not hold Inner alive across await).
    let h_close = Harness::new();
    let fake_close = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake_close.set_platform_code("feishu");
    fake_close.set_capabilities(feishu_openlark_caps(true));
    let drv_close = Arc::new(ScriptedDmDriver::new(fake_close));
    let (_conn_c, bound_c) = h_close
        .create_registered_conn(ext_ws::ADAPTER, drv_close.clone())
        .await;
    let oc_cancel = "oc_offloop_cancel_grp_0000000011";
    drv_close.set_space(
        mk_group_meta(oc_cancel, "关闭取消同步群"),
        page(two_members, true),
    );
    let c_entered = Arc::new(tokio::sync::Notify::new());
    let c_release = Arc::new(tokio::sync::Notify::new());
    drv_close.set_list_members_barrier(oc_cancel, c_entered.clone(), c_release);
    let wait_c = c_entered.notified();
    tokio::pin!(wait_c);
    wait_c.as_mut().enable();
    inbound_v2::handle_envelope_with_timeout(
        &h_close.channels,
        WS,
        &bound_c,
        env_msg(
            "ev_cancel_sync_1",
            oc_cancel,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "cancel test",
            false,
            h_close.channels.now(),
        ),
        Duration::from_secs(30),
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), wait_c)
        .await
        .expect("background list_members should enter barrier before drop");
    assert_eq!(drv_close.active_list_members(), 1);
    drop(bound_c);
    drop(h_close);
    steve_runtime::testkit::eventually(
        "in-flight member sync cancelled on Channels drop",
        || async { drv_close.active_list_members() == 0 },
    )
    .await;
}

fn setup_member_sync_group_driver_for(
    profile: CapabilityProfile,
) -> (Arc<FakeChannelDriver>, Arc<ScriptedDmDriver>) {
    let fake = Arc::new(FakeChannelDriver::new(profile));
    fake.set_platform_code("feishu");
    let mut caps = profile.capabilities();
    caps.audience = CapabilityState::available(AudienceSpec {
        can_list_spaces: true,
        can_list_members: true,
        reports_member_count: true,
        reports_external_boundary: true,
        receives_membership_events: true,
        cross_app_keys: Vec::new(),
    });
    fake.set_capabilities(caps);
    let driver = Arc::new(ScriptedDmDriver::new(fake.clone()));
    (fake, driver)
}

fn setup_member_sync_group_driver() -> (Arc<FakeChannelDriver>, Arc<ScriptedDmDriver>) {
    setup_member_sync_group_driver_for(CapabilityProfile::DelegatedUser)
}

fn setup_member_sync_bot_group_driver() -> (Arc<FakeChannelDriver>, Arc<ScriptedDmDriver>) {
    setup_member_sync_group_driver_for(CapabilityProfile::FullBot)
}

fn mk_test_group_meta(ext: &str, name: &str, avatar: Option<&str>) -> SpaceMetadata {
    SpaceMetadata {
        space_id: RemoteSpaceId::from(ext),
        kind: V2SpaceKind::Group,
        name: name.to_owned(),
        topic: None,
        avatar_url: None,
        avatar_asset_id: avatar.map(AssetId::from),
        member_count: Some(2),
        human_member_count: Some(2),
        bot_member_count: Some(0),
        external_boundary: ExternalBoundary::InternalOnly,
        shared_space_key: None,
        archived: false,
        native_url: None,
    }
}

/// SF1 regression: a background `list_members` sync parked off-loop must NEVER commit a stale
/// `{ complete: true, InternalOnly }` snapshot over a concurrent `MembershipChanged` (external
/// guest added), `SpaceUpdated(Renamed)`, `SpaceUpdated(Left)`, or connection reset (`sync_spaces`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sf1_stale_background_member_sync_cannot_overwrite_concurrent_changes() {
    use steve_channels::v2_session::V2_CALL_TIMEOUT;

    let h = Harness::new();
    let (_fake, driver) = setup_member_sync_group_driver();
    let (conn, bound) = h
        .create_registered_conn(ext_ws::ADAPTER, driver.clone())
        .await;
    h.seed_owner_and_peer_workspace_accounts();
    let now = h.channels.now();
    let two_members = vec![
        human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Owner),
        human_member(DEFAULT_PEER_ID, "Ada", MemberRole::Member),
    ];

    // 1a. Concurrent `MembershipChanged(Added)` with an external guest while sync is parked.
    let oc_ext_race = "oc_sf1_membership_race_000000001";
    driver.set_space(
        mk_test_group_meta(oc_ext_race, "成员并发群", None),
        page(two_members.clone(), true),
    );
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    driver.set_list_members_barrier(oc_ext_race, entered.clone(), release.clone());
    let wait = entered.notified();
    tokio::pin!(wait);
    wait.as_mut().enable();

    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_sf1_msg_1",
            oc_ext_race,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "start background sync",
            false,
            now,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .expect("sync should park in list_members");

    let mut guest = PrincipalRef::human("ou_external_guest_sf1", "External Guest");
    guest.kind = PrincipalKind::ExternalGuest;
    guest.is_external = true;
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("ev_sf1_guest_joined"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 10),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 10),
            payload: InboundEvent::MembershipChanged(MembershipEvent {
                space_id: RemoteSpaceId::from(oc_ext_race),
                change: MembershipChangeKind::Added,
                members: vec![SpaceMember {
                    principal: guest,
                    role: MemberRole::Member,
                    joined_at: Some(TimestampMs::new(now + 10)),
                }],
                external_boundary: Some(ExternalBoundary::HasExternal),
                member_count: Some(3),
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();

    // Release the old snapshot (even if not cancelled yet) and wait for it to drain.
    driver.clear_list_members_barrier(oc_ext_race);
    release.notify_waiters();
    eventually("stale membership sync drains", || async {
        driver.active_list_members() == 0
    })
    .await;
    tokio::task::yield_now().await;

    let eval = h.eval_space(&conn, oc_ext_race);
    assert_eq!(
        eval.scope,
        AudienceScope::SpaceOnly,
        "stale snapshot must never fail-open after external guest joined: {eval:?}"
    );
    assert_eq!(eval.reason, AudienceReason::HasExternal);
    let meta = h.v2_meta(&conn, oc_ext_race).expect("v2_meta exists");
    assert!(!meta.members_complete, "members_complete must remain false");
    assert_eq!(meta.external_boundary, ExternalBoundary::HasExternal);
    let member_count = h
        .store()
        .read(|r| -> steve_channels::ChannelResult<_> {
            let sp =
                spaces::find_as(r, WS, &conn, oc_ext_race, Some("feishu"))?.expect("space row");
            Ok(steve_store::channel_spaces::members::page(r, &sp.id, 0, 50)?.len())
        })
        .unwrap();
    assert!(
        member_count >= 3,
        "stale snapshot must not prune newly joined external guest (got {member_count})"
    );

    // 1b. Concurrent `SpaceUpdated(Renamed)` during `list_members` must not be rolled back.
    let oc_rename = "oc_sf1_rename_race_0000000000002";
    driver.set_space(
        mk_test_group_meta(oc_rename, "旧群名", None),
        page(two_members.clone(), true),
    );
    let r_entered = Arc::new(tokio::sync::Notify::new());
    let r_release = Arc::new(tokio::sync::Notify::new());
    driver.set_list_members_barrier(oc_rename, r_entered.clone(), r_release.clone());
    let r_wait = r_entered.notified();
    tokio::pin!(r_wait);
    r_wait.as_mut().enable();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_sf1_rename_msg",
            oc_rename,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "before rename",
            false,
            now + 20,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), r_wait)
        .await
        .expect("rename sync parked");
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("ev_sf1_renamed"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 25),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 25),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_rename),
                change: SpaceChangeKind::Renamed,
                metadata: Some(mk_test_group_meta(oc_rename, "新群名", None)),
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    driver.clear_list_members_barrier(oc_rename);
    r_release.notify_waiters();
    eventually("rename group sync verifies", || async {
        h.eval_space(&conn, oc_rename).scope == AudienceScope::Workspace
    })
    .await;
    let stored_name = h
        .store()
        .read(|r| -> steve_channels::ChannelResult<_> {
            Ok(spaces::find_as(r, WS, &conn, oc_rename, Some("feishu"))?
                .expect("space")
                .name)
        })
        .unwrap();
    assert_eq!(
        stored_name, "新群名",
        "stale metadata must not roll back Renamed"
    );

    // 1c. Concurrent `SpaceUpdated(Left)` cancels/rejects stale write.
    let oc_left = "oc_sf1_left_race_000000000000003";
    driver.set_space(
        mk_test_group_meta(oc_left, "退群并发测试", None),
        page(two_members.clone(), true),
    );
    let l_entered = Arc::new(tokio::sync::Notify::new());
    let l_release = Arc::new(tokio::sync::Notify::new());
    driver.set_list_members_barrier(oc_left, l_entered.clone(), l_release.clone());
    let l_wait = l_entered.notified();
    tokio::pin!(l_wait);
    l_wait.as_mut().enable();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_sf1_left_msg",
            oc_left,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "before left",
            false,
            now + 30,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), l_wait)
        .await
        .expect("left sync parked");
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("ev_sf1_left"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 35),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 35),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_left),
                change: SpaceChangeKind::Left,
                metadata: None,
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    driver.clear_list_members_barrier(oc_left);
    l_release.notify_waiters();
    eventually("left sync drains", || async {
        driver.active_list_members() == 0
    })
    .await;
    let left_meta = h.v2_meta(&conn, oc_left);
    assert!(
        left_meta.as_ref().is_none_or(|m| !m.members_complete),
        "stale sync must not mark Left space members_complete=true: {left_meta:?}"
    );

    // 1d. Connection reset (`sync_spaces`) cancels/rejects in-flight syncs and clears connection
    //     cooldowns.
    let oc_reset = "oc_sf1_conn_reset_00000000000004";
    driver.set_space(
        mk_test_group_meta(oc_reset, "重连清空群", None),
        page(two_members.clone(), true),
    );
    let x_entered = Arc::new(tokio::sync::Notify::new());
    let x_release = Arc::new(tokio::sync::Notify::new());
    driver.set_list_members_barrier(oc_reset, x_entered.clone(), x_release.clone());
    let x_wait = x_entered.notified();
    tokio::pin!(x_wait);
    x_wait.as_mut().enable();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_sf1_reset_msg",
            oc_reset,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "before sync_spaces",
            false,
            now + 40,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), x_wait)
        .await
        .expect("reset sync parked");
    h.channels.sync_spaces(WS, &conn, &[]).await.unwrap();
    driver.clear_list_members_barrier(oc_reset);
    x_release.notify_waiters();
    eventually("reset sync drains", || async {
        driver.active_list_members() == 0
    })
    .await;
    assert_eq!(
        h.eval_space(&conn, oc_reset).scope,
        AudienceScope::SpaceOnly,
        "stale sync started before sync_spaces must not commit verified state"
    );
}

/// SF2 regression: `SpaceUpdated(MetadataChanged)` arriving while an older member sync is in
/// flight must NOT silently coalesce into `Follow` and drop the post-change resync — both when
/// spare group permits exist and when all `V2_MEMBER_SYNC_CONCURRENCY` slots are saturated.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sf2_space_updated_during_inflight_sync_triggers_fresh_resync() {
    use steve_channels::v2_session::{V2_CALL_TIMEOUT, V2_MEMBER_SYNC_CONCURRENCY};

    let h = Harness::new();
    let (_fake, driver) = setup_member_sync_group_driver();
    let (conn, bound) = h
        .create_registered_conn(ext_ws::ADAPTER, driver.clone())
        .await;
    h.seed_owner_and_peer_workspace_accounts();
    let now = h.channels.now();
    let two_members = vec![
        human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Owner),
        human_member(DEFAULT_PEER_ID, "Ada", MemberRole::Member),
    ];

    // 2a. Spare slot available: old sync is parked with `complete: false`, driver switches to
    //     `complete: true`, `SpaceUpdated(MetadataChanged)` arrives -> must spawn fresh resync
    //     without requiring another inbound message.
    let oc_resync = "oc_sf2_inflight_resync_000000001";
    driver.set_space(
        mk_test_group_meta(oc_resync, "在途重拉群", None),
        page(two_members.clone(), false),
    );
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    driver.set_list_members_barrier(oc_resync, entered.clone(), release.clone());
    let wait = entered.notified();
    tokio::pin!(wait);
    wait.as_mut().enable();

    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_sf2_msg_1",
            oc_resync,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "kick stale incomplete sync",
            false,
            now,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .expect("old sync parked");
    assert_eq!(driver.list_members_calls(oc_resync), 1);

    // Provider now has the fresh complete roster; clear barrier for the new resync task.
    driver.clear_list_members_barrier(oc_resync);
    driver.set_space(
        mk_test_group_meta(oc_resync, "在途重拉群", None),
        page(two_members.clone(), true),
    );
    let t_upd = Instant::now();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("ev_sf2_meta_upd"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 10),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 10),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_resync),
                change: SpaceChangeKind::MetadataChanged,
                metadata: None,
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert!(t_upd.elapsed() < Duration::from_millis(inbound_v2::INBOUND_SLOW_HANDLE_MS));
    release.notify_waiters();

    eventually(
        "fresh resync runs and verifies after SpaceUpdated",
        || async {
            driver.list_members_calls(oc_resync) >= 2
                && h.eval_space(&conn, oc_resync).scope == AudienceScope::Workspace
        },
    )
    .await;

    // 2b. All `V2_MEMBER_SYNC_CONCURRENCY` (4) group slots saturated when `SpaceUpdated` arrives
    //     for one of the in-flight groups -> pending resync still runs automatically once the
    //     cancelled task drops its permit.
    eventually("drain before saturated sf2", || async {
        driver.active_list_members() == 0
    })
    .await;
    let sat_entered = Arc::new(tokio::sync::Notify::new());
    let sat_release = Arc::new(tokio::sync::Notify::new());
    let mut holders = Vec::new();
    for i in 0..(V2_MEMBER_SYNC_CONCURRENCY - 1) {
        let ext = format!("oc_sf2_sat_holder_{i:013}");
        driver.set_space(
            mk_test_group_meta(&ext, &format!("占位群{i}"), None),
            page(two_members.clone(), true),
        );
        driver.set_list_members_barrier(&ext, sat_entered.clone(), sat_release.clone());
        inbound_v2::handle_envelope_with_timeout(
            &h.channels,
            WS,
            &bound,
            env_msg(
                &format!("ev_sf2_hold_{i}"),
                &ext,
                PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                ActorOrigin::Peer,
                "hold slot",
                false,
                now + 20 + i as i64,
            ),
            V2_CALL_TIMEOUT,
        )
        .await
        .unwrap();
        holders.push(ext);
    }
    let oc_sat_target = "oc_sf2_sat_target_0000000000009";
    driver.set_space(
        mk_test_group_meta(oc_sat_target, "满槽重拉群", None),
        page(two_members.clone(), false),
    );
    let tgt_entered = Arc::new(tokio::sync::Notify::new());
    let tgt_release = Arc::new(tokio::sync::Notify::new());
    driver.set_list_members_barrier(oc_sat_target, tgt_entered.clone(), tgt_release.clone());
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_sf2_sat_tgt_1",
            oc_sat_target,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "take last slot",
            false,
            now + 30,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    eventually("all 4 group slots busy", || async {
        driver.active_list_members() == V2_MEMBER_SYNC_CONCURRENCY
    })
    .await;

    driver.clear_list_members_barrier(oc_sat_target);
    driver.set_space(
        mk_test_group_meta(oc_sat_target, "满槽重拉群", None),
        page(two_members, true),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("ev_sf2_sat_meta_upd"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 40),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 40),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_sat_target),
                change: SpaceChangeKind::MetadataChanged,
                metadata: None,
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    tgt_release.notify_waiters();
    eventually(
        "saturated target resyncs while other 3 holders stay parked",
        || async {
            driver.list_members_calls(oc_sat_target) >= 2
                && h.eval_space(&conn, oc_sat_target).scope == AudienceScope::Workspace
        },
    )
    .await;
    for ext in &holders {
        driver.clear_list_members_barrier(ext);
    }
    sat_release.notify_waiters();
    eventually("holders drain cleanly", || async {
        driver.active_list_members() == 0
    })
    .await;
}

/// SF3 regression:
/// 1. Concurrent `SpaceUpdated(AvatarChanged)` during long `list_members` pagination must not be
///    followed by a stale 6 h `record_absent` cooldown.
/// 2. Concurrent `SpaceUpdated(AvatarChanged, Some(new_asset))` must not be rolled back to an older
///    `avatar_asset_id` fetched before pagination.
/// 3. Unnamed group `CachedCooldown` in `SpacePrefetchCache` must be cleared by
///    `SpaceUpdated(AvatarChanged, metadata: None)` instead of reusing stale absent metadata.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sf3_member_sync_avatar_cache_and_rollback_guards() {
    use steve_channels::v2_session::V2_CALL_TIMEOUT;

    let h = Harness::new();
    let (_fake, driver) = setup_member_sync_group_driver();
    let (conn, bound) = h
        .create_registered_conn(ext_ws::ADAPTER, driver.clone())
        .await;
    h.seed_owner_and_peer_workspace_accounts();
    let now = h.channels.now();
    let two_members = vec![
        human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Owner),
        human_member(DEFAULT_PEER_ID, "Ada", MemberRole::Member),
    ];

    // 3a. Named group initially without avatar: `get_space` returns `None`, `list_members` parks,
    //     `AvatarChanged(metadata: None)` arrives -> when `list_members` finishes, avatar backfill
    //     must NOT be stuck in 6 h cooldown; the next message backfills `ast_sf3_new_1`.
    let oc_absent = "oc_sf3_avatar_absent_00000000001";
    driver.set_space(
        mk_test_group_meta(oc_absent, "无头像并发群", None),
        page(two_members.clone(), true),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_sf3_seed_abs",
            oc_absent,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "seed named group",
            true,
            now - 1_000,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    let a_entered = Arc::new(tokio::sync::Notify::new());
    let a_release = Arc::new(tokio::sync::Notify::new());
    driver.set_list_members_barrier(oc_absent, a_entered.clone(), a_release.clone());
    let a_wait = a_entered.notified();
    tokio::pin!(a_wait);
    a_wait.as_mut().enable();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_sf3_abs_1",
            oc_absent,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "start member sync",
            false,
            now,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), a_wait)
        .await
        .expect("list_members entered after get_space");

    // Now the group sets an avatar and emits `AvatarChanged` without inline metadata.
    driver.set_space(
        mk_test_group_meta(oc_absent, "无头像并发群", Some("ast_sf3_new_1")),
        page(two_members.clone(), true),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("ev_sf3_avatar_changed_none"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 10),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 10),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_absent),
                change: SpaceChangeKind::AvatarChanged,
                metadata: None,
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();

    // Let the in-flight member sync finish with its stale `avatar_asset_id: None` metadata.
    driver.clear_list_members_barrier(oc_absent);
    a_release.notify_waiters();
    eventually("member sync verifies oc_absent", || async {
        h.eval_space(&conn, oc_absent).scope == AudienceScope::Workspace
    })
    .await;

    // Next inbound message must trigger background group avatar backfill (NOT suppressed by 6 h TTL).
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_sf3_abs_2",
            oc_absent,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "should backfill avatar",
            false,
            now + 20,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    eventually(
        "avatar backfilled after AvatarChanged during member sync",
        || async {
            h.v2_meta(&conn, oc_absent)
                .and_then(|m| m.avatar_asset_id)
                .as_deref()
                == Some("ast_sf3_new_1")
        },
    )
    .await;

    // 3b. Avatar rollback: `get_space` fetched `ast_sf3_old`, concurrent `AvatarChanged` wrote
    //     `ast_sf3_newer` while `list_members` was parked -> finishing sync keeps `ast_sf3_newer`.
    let oc_roll = "oc_sf3_avatar_rollback_000000002";
    driver.set_space(
        mk_test_group_meta(oc_roll, "头像回滚群", Some("ast_sf3_old")),
        page(two_members.clone(), true),
    );
    let b_entered = Arc::new(tokio::sync::Notify::new());
    let b_release = Arc::new(tokio::sync::Notify::new());
    driver.set_list_members_barrier(oc_roll, b_entered.clone(), b_release.clone());
    let b_wait = b_entered.notified();
    tokio::pin!(b_wait);
    b_wait.as_mut().enable();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_sf3_roll_1",
            oc_roll,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "sync with old avatar",
            false,
            now + 30,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), b_wait)
        .await
        .expect("rollback sync parked");
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("ev_sf3_roll_upd"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 35),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 35),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_roll),
                change: SpaceChangeKind::AvatarChanged,
                metadata: Some(mk_test_group_meta(
                    oc_roll,
                    "头像回滚群",
                    Some("ast_sf3_newer"),
                )),
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    driver.clear_list_members_barrier(oc_roll);
    b_release.notify_waiters();
    eventually("rollback group verifies", || async {
        h.eval_space(&conn, oc_roll).scope == AudienceScope::Workspace
    })
    .await;
    assert_eq!(
        h.v2_meta(&conn, oc_roll)
            .and_then(|m| m.avatar_asset_id)
            .as_deref(),
        Some("ast_sf3_newer"),
        "stale member sync metadata must never roll back a newer avatar_asset_id"
    );

    // 3c. Unnamed group `CachedCooldown` path: first message populates `SpacePrefetchCache` with
    //     empty-name + `avatar_asset_id: None`; `AvatarChanged(metadata: None)` clears BOTH caches
    //     so the next message fetches fresh metadata (`ast_sf3_unnamed_new`).
    let oc_unnamed = "oc_sf3_unnamed_cached_0000000003";
    driver.set_space(
        mk_test_group_meta(oc_unnamed, "", None),
        page(two_members.clone(), true),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_sf3_un_1",
            oc_unnamed,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "first unnamed msg",
            false,
            now + 50,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    eventually("unnamed first sync verifies", || async {
        h.eval_space(&conn, oc_unnamed).scope == AudienceScope::Workspace
    })
    .await;
    let gs_before = driver.get_space_calls(oc_unnamed);

    driver.set_space(
        mk_test_group_meta(oc_unnamed, "", Some("ast_sf3_unnamed_new")),
        page(two_members, true),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("ev_sf3_un_avatar"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 60),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 60),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_unnamed),
                change: SpaceChangeKind::AvatarChanged,
                metadata: None,
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_sf3_un_2",
            oc_unnamed,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "second unnamed msg after AvatarChanged",
            false,
            now + 70,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    eventually(
        "unnamed group picks up new avatar after AvatarChanged",
        || async {
            driver.get_space_calls(oc_unnamed) > gs_before
                && h.v2_meta(&conn, oc_unnamed)
                    .and_then(|m| m.avatar_asset_id)
                    .as_deref()
                    == Some("ast_sf3_unnamed_new")
        },
    )
    .await;
}

/// SF4 additional coverage: `SpaceUpdated(Joined)` non-blocking (plus N3 Group metadata overriding
/// stale `kind == "dm"`), DM mid-budget `Follow` waking promptly on leader completion, and overall
/// pagination budget truncation (`call_timeout * 2`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sf4_joined_offloop_dm_mid_budget_follow_and_total_pagination_budget() {
    use steve_channels::v2_session::{V2_CALL_TIMEOUT, V2_MEMBER_SYNC_INLINE_WAIT};

    let h = Harness::new();
    let (_fake, driver) = setup_member_sync_group_driver();
    let (conn, bound) = h
        .create_registered_conn(ext_ws::ADAPTER, driver.clone())
        .await;
    h.seed_owner_and_peer_workspace_accounts();
    let now = h.channels.now();
    let two_members = vec![
        human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Owner),
        human_member(DEFAULT_PEER_ID, "Ada", MemberRole::Member),
    ];

    // 4a. `SpaceUpdated(Joined)` with hanging `list_members` never blocks inbound loop, even if a
    //     legacy row was misclassified as `kind == "dm"` when `ev.metadata.kind == Group` (N3).
    let oc_joined = "oc_sf4_joined_group_000000000001";
    driver.set_space(
        mk_test_group_meta(oc_joined, "新加群非阻塞", None),
        page(two_members.clone(), true),
    );
    let j_entered = Arc::new(tokio::sync::Notify::new());
    let j_release = Arc::new(tokio::sync::Notify::new());
    driver.set_list_members_barrier(oc_joined, j_entered.clone(), j_release.clone());
    let j_wait = j_entered.notified();
    tokio::pin!(j_wait);
    j_wait.as_mut().enable();
    let t_join = Instant::now();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("ev_sf4_joined"),
            cursor: None,
            occurred_at: TimestampMs::new(now),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_joined),
                change: SpaceChangeKind::Joined,
                metadata: Some(mk_test_group_meta(oc_joined, "新加群非阻塞", None)),
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert!(
        t_join.elapsed() < V2_MEMBER_SYNC_INLINE_WAIT,
        "SpaceUpdated(Joined) for a group must not wait on inline budget: {:?}",
        t_join.elapsed()
    );
    tokio::time::timeout(Duration::from_secs(5), j_wait)
        .await
        .expect("Joined background sync entered barrier");
    driver.clear_list_members_barrier(oc_joined);
    j_release.notify_waiters();
    eventually("Joined group verifies off-loop", || async {
        h.eval_space(&conn, oc_joined).scope == AudienceScope::Workspace
    })
    .await;

    // 4b. DM mid-budget `Follow`: two concurrent DM messages coalesce onto one `list_members` call
    //     and both wake immediately when the barrier releases inside the 2 s inline budget.
    let oc_dm_mid = "oc_sf4_dm_mid_follow_00000000002";
    driver.set_space(
        dm_meta(
            oc_dm_mid,
            V2SpaceKind::Direct,
            Some(2),
            Some(2),
            Some(0),
            ExternalBoundary::InternalOnly,
        ),
        page(two_members.clone(), true),
    );
    let dm_entered = Arc::new(tokio::sync::Notify::new());
    let dm_release = Arc::new(tokio::sync::Notify::new());
    driver.set_list_members_barrier(oc_dm_mid, dm_entered.clone(), dm_release.clone());
    let dm_wait = dm_entered.notified();
    tokio::pin!(dm_wait);
    dm_wait.as_mut().enable();

    let ch1 = h.channels.clone();
    let b1 = bound.clone();
    let f1 = tokio::spawn(async move {
        inbound_v2::handle_envelope_with_timeout(
            &ch1,
            WS,
            &b1,
            env_msg(
                "ev_sf4_dm_1",
                oc_dm_mid,
                PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                ActorOrigin::Peer,
                "first",
                false,
                now + 10,
            ),
            V2_CALL_TIMEOUT,
        )
        .await
        .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(5), dm_wait)
        .await
        .expect("DM leader entered barrier");

    let ch2 = h.channels.clone();
    let b2 = bound.clone();
    let f2 = tokio::spawn(async move {
        inbound_v2::handle_envelope_with_timeout(
            &ch2,
            WS,
            &b2,
            env_msg(
                "ev_sf4_dm_2",
                oc_dm_mid,
                PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                ActorOrigin::Peer,
                "mid-budget follow",
                false,
                now + 11,
            ),
            V2_CALL_TIMEOUT,
        )
        .await
        .unwrap()
    });
    eventually(
        "second DM message subscribes as mid-budget Follow",
        || async { inbound_v2::member_sync_inflight_waiters(&h.channels, &conn, oc_dm_mid) >= 2 },
    )
    .await;
    driver.clear_list_members_barrier(oc_dm_mid);
    dm_release.notify_waiters();
    let (r1, r2) = tokio::join!(f1, f2);
    r1.unwrap();
    r2.unwrap();
    assert_eq!(driver.list_members_calls(oc_dm_mid), 1);
    assert_eq!(
        h.eval_space(&conn, oc_dm_mid).scope,
        AudienceScope::Workspace
    );

    // 4c. Overall pagination budget (`call_timeout * 2`, capped by `V2_MEMBER_SYNC_TOTAL_TIMEOUT`)
    //     truncates slow multi-page `list_members` cleanly and fails closed (`SpaceOnly`).
    let oc_paged = "oc_sf4_paged_budget_000000000003";
    driver.set_space(
        mk_test_group_meta(oc_paged, "多页预算截断群", None),
        page(two_members.clone(), false),
    );
    for p in 0..6 {
        let tok = (p > 0).then(|| format!("p_{p}"));
        let next = (p < 5).then(|| format!("p_{}", p + 1));
        driver.set_member_page(
            oc_paged,
            tok.as_deref(),
            MemberListPage {
                members: vec![human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Owner)],
                next_page_token: next,
                complete: p == 5,
            },
            Duration::from_millis(120),
        );
    }
    let short_timeout = Duration::from_millis(200);
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_sf4_paged_1",
            oc_paged,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "trigger multi-page budget",
            false,
            now + 20,
        ),
        short_timeout,
    )
    .await
    .unwrap();
    eventually("multi-page sync stops within total budget", || async {
        driver.list_members_calls(oc_paged) >= 2 && driver.active_list_members() == 0
    })
    .await;
    assert!(
        driver.list_members_calls(oc_paged) < 6,
        "overall pagination budget (2 * call_timeout = 400ms) must stop before fetching all 6 slow pages (got {})",
        driver.list_members_calls(oc_paged)
    );
    assert_eq!(
        h.eval_space(&conn, oc_paged).scope,
        AudienceScope::SpaceOnly,
        "budget-truncated pagination must fail closed"
    );
}

/// R2-2 regression: when Bot and personal connections share one `spaces.id`, invalidation and
/// writeback guards must cover every active connection on that space without clobbering sibling
/// spaces.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r3_dual_connection_shared_space_leave_and_cross_conn_invalidation() {
    use steve_channels::v2_session::V2_CALL_TIMEOUT;

    let h = Harness::new();
    h.seed_owner_and_peer_workspace_accounts();
    let now = h.channels.now();

    let (_own_fake, own_driver) = setup_member_sync_group_driver();
    let (conn_own, own_bound) = h
        .create_registered_conn(ext_ws::ADAPTER, own_driver.clone())
        .await;
    h.store()
        .write(|w| {
            spaces::ensure_channel_settings(
                w,
                WS,
                &conn_own,
                steve_channels::spaces::Mode::Own,
                now,
            )
        })
        .expect("ensure own mode settings");

    let bot_fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    bot_fake.set_platform_code("feishu");
    let mut bot_caps = CapabilityProfile::FullBot.capabilities();
    bot_caps.audience = CapabilityState::available(AudienceSpec {
        can_list_spaces: true,
        can_list_members: true,
        reports_member_count: true,
        reports_external_boundary: true,
        receives_membership_events: true,
        cross_app_keys: Vec::new(),
    });
    bot_fake.set_capabilities(bot_caps);
    let bot_driver = Arc::new(ScriptedDmDriver::new(bot_fake.clone()));
    let (conn_bot, bot_bound) = h
        .create_registered_conn(ext_ws::BOT_ADAPTER, bot_driver.clone())
        .await;

    let two_members = vec![
        human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Owner),
        human_member(DEFAULT_PEER_ID, "Ada", MemberRole::Member),
    ];

    let link_shared_group = |ext: &str, name: &str| {
        h.store()
            .write(|w| -> steve_channels::ChannelResult<String> {
                let (sp, _) = spaces::locate_or_create(
                    w,
                    &NewSpace {
                        ws: WS,
                        system_id: ext_ws::SYSTEM,
                        connection_id: &conn_own,
                        kind: steve_channels::channel::SpaceKind::Group,
                        external_id: ext,
                        name,
                        member_count: 2,
                        bot_count: Some(0),
                        has_external: false,
                        membership_verified_conn: None,
                        participation_mode: steve_types::ParticipationMode::Active,
                        now,
                        platform: Some("feishu"),
                    },
                )?;
                registration::see(w, WS, &sp.id, &conn_bot, Some("feishu"), now)?;
                Ok(sp.id)
            })
            .expect("link dual-connection group")
    };

    // Keep an unrelated space verified by `conn_bot` to assert per-space isolation.
    let oc_bot_other = "oc_r3_bot_other_group_00000001";
    bot_driver.set_space(
        mk_test_group_meta(oc_bot_other, "Bot独立群", None),
        page(two_members.clone(), true),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bot_bound,
        env_msg(
            "ev_r3_other_m1",
            oc_bot_other,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "seed unrelated bot group",
            false,
            now,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    eventually("unrelated bot group completes member sync", || async {
        h.v2_meta(&conn_bot, oc_bot_other)
            .is_some_and(|m| m.members_complete)
    })
    .await;
    assert_eq!(
        h.eval_space(&conn_bot, oc_bot_other).scope,
        AudienceScope::Workspace
    );

    // Part A: `conn_own` leaves a shared group while `conn_bot` remains active.
    let oc_shared_leave = "oc_r3_dual_shared_leave_0000001";
    let shared_leave_id = link_shared_group(oc_shared_leave, "双连接退群测试");
    h.store()
        .read(|r| -> steve_channels::ChannelResult<()> {
            let sp_own = spaces::find_as(r, WS, &conn_own, oc_shared_leave, Some("feishu"))?
                .expect("own sees shared");
            let sp_bot = spaces::find_as(r, WS, &conn_bot, oc_shared_leave, Some("feishu"))?
                .expect("bot sees shared");
            assert_eq!(sp_own.id, shared_leave_id);
            assert_eq!(sp_bot.id, shared_leave_id);
            Ok(())
        })
        .unwrap();

    own_driver.set_space(
        mk_test_group_meta(oc_shared_leave, "双连接退群测试", None),
        page(two_members.clone(), true),
    );
    bot_driver.set_space(
        mk_test_group_meta(oc_shared_leave, "双连接退群测试", None),
        page(two_members.clone(), true),
    );
    let leave_entered = Arc::new(tokio::sync::Notify::new());
    let leave_release = Arc::new(tokio::sync::Notify::new());
    own_driver.set_list_members_barrier(
        oc_shared_leave,
        leave_entered.clone(),
        leave_release.clone(),
    );
    let wait_leave = leave_entered.notified();
    tokio::pin!(wait_leave);
    wait_leave.as_mut().enable();

    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &own_bound,
        env_msg(
            "ev_r3_leave_m1",
            oc_shared_leave,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "before own leaves",
            false,
            now + 10,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), wait_leave)
        .await
        .expect("own background sync parked");

    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &own_bound,
        InboundEnvelope {
            event_id: EventId::new("ev_r3_own_left"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 20),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 20),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_shared_leave),
                change: SpaceChangeKind::Left,
                metadata: None,
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();

    h.store()
        .read(|r| -> steve_store::Result<()> {
            let row = steve_store::channel_spaces::rows::get(r, &shared_leave_id)?.unwrap();
            assert_eq!(
                row.status, "active",
                "space stays active while conn_bot remains"
            );
            assert!(!steve_store::channel_spaces::is_active_connection(
                r,
                &shared_leave_id,
                &conn_own
            )?);
            assert!(steve_store::channel_spaces::is_active_connection(
                r,
                &shared_leave_id,
                &conn_bot
            )?);
            Ok(())
        })
        .unwrap();

    own_driver.clear_list_members_barrier(oc_shared_leave);
    leave_release.notify_waiters();
    eventually("departed own sync drains", || async {
        own_driver.active_list_members() == 0
    })
    .await;

    let bot_eval_before = h.eval_space(&conn_bot, oc_shared_leave);
    assert_eq!(bot_eval_before.scope, AudienceScope::SpaceOnly);
    let meta_after_leave = h.v2_meta(&conn_bot, oc_shared_leave).unwrap();
    assert!(!meta_after_leave.members_complete);

    // Staying connection (`conn_bot`) can still sync and verify the shared group, and its
    // unrelated verified group stays intact.
    assert!(
        h.channels
            .sync_space_members_v2(WS, &conn_bot, oc_shared_leave)
            .await
            .expect("staying bot sync")
    );
    assert_eq!(
        h.eval_space(&conn_bot, oc_shared_leave).scope,
        AudienceScope::Workspace
    );
    assert_eq!(
        h.eval_space(&conn_bot, oc_bot_other).scope,
        AudienceScope::Workspace
    );

    // Direct `sync_space_members_v2` call from departed `conn_own` (with `stale_check = None`)
    // must still refuse writeback via `is_active_connection` and preserve `conn_bot`'s snapshot.
    let mut single_human_meta = mk_test_group_meta(oc_shared_leave, "双连接退群测试", None);
    single_human_meta.member_count = Some(1);
    single_human_meta.human_member_count = Some(1);
    own_driver.set_space(
        single_human_meta,
        page(
            vec![human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Owner)],
            true,
        ),
    );
    let own_committed = h
        .channels
        .sync_space_members_v2(WS, &conn_own, oc_shared_leave)
        .await
        .expect("departed conn direct sync returns Ok(false)");
    assert!(
        !own_committed,
        "departed conn_own must not write back while space stays active for conn_bot"
    );
    h.store()
        .read(|r| -> steve_store::Result<()> {
            let row = steve_store::channel_spaces::rows::get(r, &shared_leave_id)?.unwrap();
            assert_eq!(
                row.membership_verified_conn.as_deref(),
                Some(conn_bot.as_str())
            );
            let meta = space_v2::get_meta(r, &shared_leave_id)?.unwrap();
            assert!(meta.members_complete);
            assert_eq!(
                steve_store::channel_spaces::members::page(r, &shared_leave_id, 0, 50)?.len(),
                2,
                "departed conn_own snapshot must not prune Peer"
            );
            let unrelated = spaces::find_as(r, WS, &conn_bot, oc_bot_other, Some("feishu"))
                .unwrap()
                .unwrap();
            assert_eq!(
                unrelated.membership_verified_conn.as_deref(),
                Some(conn_bot.as_str())
            );
            Ok(())
        })
        .unwrap();

    // Part B: `MembershipChanged(HasExternal)` on `conn_bot` invalidates in-flight `conn_own`.
    let oc_shared_xconn = "oc_r3_dual_xconn_ext_0000000002";
    let shared_xconn_id = link_shared_group(oc_shared_xconn, "跨连接失效群");
    own_driver.set_space(
        mk_test_group_meta(oc_shared_xconn, "跨连接失效群", None),
        page(two_members.clone(), true),
    );
    bot_driver.set_space(
        mk_test_group_meta(oc_shared_xconn, "跨连接失效群", None),
        page(two_members.clone(), true),
    );
    let x_entered = Arc::new(tokio::sync::Notify::new());
    let x_release = Arc::new(tokio::sync::Notify::new());
    own_driver.set_list_members_barrier(oc_shared_xconn, x_entered.clone(), x_release.clone());
    let wait_x = x_entered.notified();
    tokio::pin!(wait_x);
    wait_x.as_mut().enable();

    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &own_bound,
        env_msg(
            "ev_r3_xconn_m1",
            oc_shared_xconn,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "before bot sees external guest",
            false,
            now + 30,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), wait_x)
        .await
        .expect("own xconn sync parked");

    let mut guest = PrincipalRef::human("ou_r3_ext_guest", "Ext Guest");
    guest.kind = PrincipalKind::ExternalGuest;
    guest.is_external = true;
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bot_bound,
        InboundEnvelope {
            event_id: EventId::new("ev_r3_bot_ext_add"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 35),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 35),
            payload: InboundEvent::MembershipChanged(MembershipEvent {
                space_id: RemoteSpaceId::from(oc_shared_xconn),
                change: MembershipChangeKind::Added,
                members: vec![SpaceMember {
                    principal: guest,
                    role: MemberRole::Member,
                    joined_at: Some(TimestampMs::new(now + 35)),
                }],
                external_boundary: Some(ExternalBoundary::HasExternal),
                member_count: Some(3),
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();

    own_driver.clear_list_members_barrier(oc_shared_xconn);
    x_release.notify_waiters();
    eventually("stale own xconn sync drains", || async {
        own_driver.active_list_members() == 0
    })
    .await;

    let eval_x = h.eval_space(&conn_bot, oc_shared_xconn);
    assert_eq!(eval_x.scope, AudienceScope::SpaceOnly);
    assert_eq!(eval_x.reason, AudienceReason::HasExternal);
    let meta_x = h.v2_meta(&conn_own, oc_shared_xconn).unwrap();
    assert!(!meta_x.members_complete);
    assert_eq!(meta_x.external_boundary, ExternalBoundary::HasExternal);
    h.store()
        .read(|r| -> steve_store::Result<()> {
            let row = steve_store::channel_spaces::rows::get(r, &shared_xconn_id)?.unwrap();
            assert_eq!(row.membership_verified_conn, None);
            assert!(
                steve_store::channel_spaces::members::page(r, &shared_xconn_id, 0, 50)?
                    .iter()
                    .any(|m| m.name == "Ext Guest"),
                "stale conn_own snapshot must not prune guest added via conn_bot"
            );
            Ok(())
        })
        .unwrap();

    // Part C: `SpaceUpdated(ExternalBoundaryChanged)` on `conn_bot` invalidates in-flight `conn_own`.
    let oc_shared_ext = "oc_r3_dual_ext_upd_00000000003";
    let shared_ext_id = link_shared_group(oc_shared_ext, "跨连接边界变更群");
    own_driver.set_space(
        mk_test_group_meta(oc_shared_ext, "跨连接边界变更群", None),
        page(two_members.clone(), true),
    );
    let mut updated_ext_meta = mk_test_group_meta(oc_shared_ext, "跨连接边界变更群", None);
    updated_ext_meta.external_boundary = ExternalBoundary::HasExternal;
    let mut bot_ext_members = two_members;
    bot_ext_members.push(human_member(
        "ou_r3_bot_boundary_peer",
        "Boundary Peer",
        MemberRole::Member,
    ));
    bot_driver.set_space(updated_ext_meta.clone(), page(bot_ext_members, true));

    let e_entered = Arc::new(tokio::sync::Notify::new());
    let e_release = Arc::new(tokio::sync::Notify::new());
    own_driver.set_list_members_barrier(oc_shared_ext, e_entered.clone(), e_release.clone());
    let wait_e = e_entered.notified();
    tokio::pin!(wait_e);
    wait_e.as_mut().enable();

    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &own_bound,
        env_msg(
            "ev_r3_ext_m1",
            oc_shared_ext,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "before bot sees boundary change",
            false,
            now + 40,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), wait_e)
        .await
        .expect("own ext sync parked");
    assert!(
        inbound_v2::member_sync_is_inflight(&h.channels, &conn_own, oc_shared_ext),
        "conn_own sync must be in-flight while parked"
    );

    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bot_bound,
        InboundEnvelope {
            event_id: EventId::new("ev_r3_bot_ext_upd"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 45),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 45),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_shared_ext),
                change: SpaceChangeKind::ExternalBoundaryChanged,
                metadata: Some(updated_ext_meta),
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert!(
        !inbound_v2::member_sync_is_inflight(&h.channels, &conn_own, oc_shared_ext),
        "SpaceUpdated on conn_bot must cancel conn_own in-flight sync"
    );
    eventually(
        "conn_bot finishes fresh resync after ExternalBoundaryChanged",
        || async {
            bot_driver.list_members_calls(oc_shared_ext) >= 1
                && bot_driver.active_list_members() == 0
                && h.v2_meta(&conn_bot, oc_shared_ext).is_some_and(|m| {
                    m.members_complete && m.external_boundary == ExternalBoundary::HasExternal
                })
        },
    )
    .await;

    own_driver.clear_list_members_barrier(oc_shared_ext);
    e_release.notify_waiters();
    eventually("stale own ext sync drains", || async {
        own_driver.active_list_members() == 0
    })
    .await;

    let eval_ext = h.eval_space(&conn_bot, oc_shared_ext);
    assert_eq!(eval_ext.scope, AudienceScope::SpaceOnly);
    assert_eq!(eval_ext.reason, AudienceReason::HasExternal);
    let meta_ext = h.v2_meta(&conn_own, oc_shared_ext).unwrap();
    assert!(meta_ext.members_complete);
    assert_eq!(meta_ext.external_boundary, ExternalBoundary::HasExternal);
    h.store()
        .read(|r| -> steve_store::Result<()> {
            assert!(
                steve_store::channel_spaces::members::page(r, &shared_ext_id, 0, 50)?
                    .iter()
                    .any(|m| m.name == "Boundary Peer"),
                "stale conn_own snapshot must not overwrite conn_bot's fresh 3-member sync"
            );
            Ok(())
        })
        .unwrap();
}

/// R2-1 regression: session exit (`v2_session` unregister) and connection lifecycle stop/pause
/// (`lifecycle::clear_verified_for_conn`) must invalidate both persisted verification and active
/// in-flight member syncs for that connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r3_lifecycle_stop_and_v2_session_exit_invalidate_inflight_member_sync() {
    let two_members = vec![
        human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Owner),
        human_member(DEFAULT_PEER_ID, "Ada", MemberRole::Member),
    ];

    // 1a. `v2_session::run_v2_session` exit unregisters the driver and cancels in-flight sync.
    {
        let h = Harness::new();
        h.seed_owner_and_peer_workspace_accounts();
        let (fake, driver) = setup_member_sync_group_driver();
        let oc_sess = "oc_r3_sess_exit_grp_000000001";
        driver.set_space(
            mk_test_group_meta(oc_sess, "会话退出失效群", None),
            page(two_members.clone(), true),
        );
        let sess_entered = Arc::new(tokio::sync::Notify::new());
        let sess_release = Arc::new(tokio::sync::Notify::new());
        driver.set_list_members_barrier(oc_sess, sess_entered.clone(), sess_release.clone());
        let wait_sess = sess_entered.notified();
        tokio::pin!(wait_sess);
        wait_sess.as_mut().enable();

        let (conn_sess, _) = h
            .create_registered_conn(ext_ws::ADAPTER, driver.clone())
            .await;
        h.channels.drivers().unregister(&conn_sess);

        let sess_cancel = tokio_util::sync::CancellationToken::new();
        let cfg = v2_session::V2SessionConfig {
            reconnect_base: Duration::from_millis(20),
            reconnect_max: Duration::from_millis(80),
            call_timeout: Duration::from_secs(5),
            gap_page_limit: 50,
            gap_max_pages: 3,
            gap_max_spaces: 10,
            ..v2_session::V2SessionConfig::default()
        };
        let sess_task = tokio::spawn(v2_session::run_v2_session(
            h.channels.clone(),
            WS.to_owned(),
            conn_sess.clone(),
            driver.clone(),
            cfg,
            sess_cancel.clone(),
        ));
        eventually("v2_session subscribes and registers driver", || async {
            h.channels.drivers().get(&conn_sess).is_some() && fake.subscriber_count() > 0
        })
        .await;

        fake.inject_message(
            RemoteSpaceId::from(oc_sess),
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            MessageContent::plain("trigger before exit"),
            None,
            None,
        );
        tokio::time::timeout(Duration::from_secs(5), wait_sess)
            .await
            .expect("session sync entered barrier");

        sess_cancel.cancel();
        sess_task
            .await
            .expect("session task joined")
            .expect("clean shutdown");
        assert!(h.channels.drivers().get(&conn_sess).is_none());

        driver.clear_list_members_barrier(oc_sess);
        sess_release.notify_waiters();
        eventually("cancelled session member sync drains", || async {
            driver.active_list_members() == 0
        })
        .await;

        assert_eq!(
            h.eval_space(&conn_sess, oc_sess).scope,
            AudienceScope::SpaceOnly
        );
        assert!(
            h.v2_meta(&conn_sess, oc_sess)
                .is_none_or(|m| !m.members_complete),
            "sync in flight at session exit must never commit complete snapshot"
        );
    }

    // 1b. Connection pause through `ConnectionRuntime` (`lifecycle::clear_verified_for_conn`)
    //     clears already-verified spaces AND invalidates active in-flight member syncs.
    {
        let h = Harness::new();
        h.seed_owner_and_peer_workspace_accounts();
        let (fake, driver) = setup_member_sync_group_driver();

        let oc_verified = "oc_r3_lifecycle_verified_0001";
        let oc_inflight = "oc_r3_lifecycle_inflight_0002";
        driver.set_space(
            mk_test_group_meta(oc_verified, "已验证停机清空群", None),
            page(two_members.clone(), true),
        );
        driver.set_space(
            mk_test_group_meta(oc_inflight, "在途停机取消群", None),
            page(two_members, true),
        );

        let srv = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, driver.clone())
            .await
            .expect("start ws server");
        let mut fields = BTreeMap::new();
        fields.insert(ext_ws::URL.to_string(), Zeroizing::new(srv.ws_url()));
        fields.insert(
            ext_ws::TOKEN.to_string(),
            Zeroizing::new(DEFAULT_TEST_WS_TOKEN.to_string()),
        );
        let conn_lc = h
            .conns
            .create(&caller(WS, ME), ext_ws::ADAPTER, &fields, json!({}))
            .await
            .expect("create lifecycle ws conn")
            .id;
        h.flush_events().await;
        eventually("lifecycle runtime connects v2 driver", || async {
            h.channels.drivers().get(&conn_lc).is_some() && fake.subscriber_count() > 0
        })
        .await;

        fake.inject_message(
            RemoteSpaceId::from(oc_verified),
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            MessageContent::plain("verify first"),
            None,
            None,
        );
        eventually("verified group completes member sync", || async {
            h.v2_meta(&conn_lc, oc_verified)
                .is_some_and(|m| m.members_complete)
                && h.eval_space(&conn_lc, oc_verified).scope == AudienceScope::Workspace
        })
        .await;

        let lc_entered = Arc::new(tokio::sync::Notify::new());
        let lc_release = Arc::new(tokio::sync::Notify::new());
        driver.set_list_members_barrier(oc_inflight, lc_entered.clone(), lc_release.clone());
        let wait_lc = lc_entered.notified();
        tokio::pin!(wait_lc);
        wait_lc.as_mut().enable();

        fake.inject_message(
            RemoteSpaceId::from(oc_inflight),
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            MessageContent::plain("park during pause"),
            None,
            None,
        );
        tokio::time::timeout(Duration::from_secs(5), wait_lc)
            .await
            .expect("inflight lifecycle sync parked");
        assert!(
            inbound_v2::member_sync_is_inflight(&h.channels, &conn_lc, oc_inflight),
            "lifecycle sync must be in-flight while parked"
        );

        seed::connections::set_connection_status(h.env.store(), &conn_lc, "paused")
            .expect("pause connection");
        h.tx.send(steve_modules::testkit::notification(
            steve_types::ChannelsEvent::Connection {
                id: conn_lc.clone().into(),
                ws: WS.into(),
            },
        ))
        .await
        .expect("deliver pause event");

        eventually(
            "paused lifecycle clears verification and unregisters driver",
            || async {
                h.channels.drivers().get(&conn_lc).is_none()
                    && h.eval_space(&conn_lc, oc_verified).scope == AudienceScope::SpaceOnly
                    && !inbound_v2::member_sync_is_inflight(&h.channels, &conn_lc, oc_inflight)
            },
        )
        .await;

        driver.clear_list_members_barrier(oc_inflight);
        lc_release.notify_waiters();
        eventually("paused lifecycle server handler drains", || async {
            driver.active_list_members() == 0
        })
        .await;
        assert_eq!(
            h.eval_space(&conn_lc, oc_inflight).scope,
            AudienceScope::SpaceOnly
        );
        assert!(
            h.v2_meta(&conn_lc, oc_inflight)
                .is_none_or(|m| !m.members_complete)
        );
        h.store()
            .read(|r| -> steve_channels::ChannelResult<()> {
                let row = spaces::find_as(r, WS, &conn_lc, oc_verified, Some("feishu"))?
                    .expect("verified row exists");
                assert_eq!(row.membership_verified_conn, None);
                Ok(())
            })
            .unwrap();
    }
}

async fn spawn_and_park_uncancelled(
    channels: &Channels,
    conn: &str,
    bound: &Arc<steve_channels::drivers::BoundDriver>,
    driver: &ScriptedDmDriver,
    space_ext: &str,
    is_dm: bool,
) -> (
    tokio::task::JoinHandle<steve_channels::ChannelResult<Option<inbound_v2::MemberSyncOutcome>>>,
    Arc<tokio::sync::Notify>,
) {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    driver.set_list_members_barrier(space_ext, entered.clone(), release.clone());
    let wait = entered.notified();
    tokio::pin!(wait);
    wait.as_mut().enable();
    let ch = channels.clone();
    let conn_owned = conn.to_owned();
    let bound_cloned = Arc::clone(bound);
    let space_owned = space_ext.to_owned();
    let handle = tokio::spawn(async move {
        inbound_v2::run_member_sync_v2_uncancelled_for_test(
            &ch,
            WS,
            &conn_owned,
            &bound_cloned,
            &space_owned,
            is_dm,
            steve_channels::v2_session::V2_CALL_TIMEOUT,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .expect("uncancelled sync parked in list_members");
    driver.clear_list_members_barrier(space_ext);
    (handle, release)
}

/// R2-4 regression: `MembershipChanged` and direct `on_space_event(MembersAdded | MembersRemoved)`
/// apply member deltas, clear `members_complete` / `membership_verified_*`, and invalidate
/// in-flight member syncs in ONE SQLite write transaction so no sync can prune/resurrect members
/// in a between-transaction window.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r2_4_membership_changed_single_txn_closes_prune_window() {
    use steve_channels::v2_session::V2_CALL_TIMEOUT;
    use steve_types::{BusEvent, ChannelsEvent, DomainEvent};

    #[derive(Clone)]
    struct CommitProbe {
        target_space_id: String,
        target_space_ext: String,
        watched_conn: String,
        check_handle: String,
        channels: Channels,
        release: Arc<tokio::sync::Notify>,
    }

    #[derive(Debug, Clone)]
    struct CommitSnapshot {
        member_present: bool,
        members_complete: bool,
        human_member_count: Option<u32>,
        bot_member_count: Option<u32>,
        verified_conn: Option<String>,
        external_boundary: ExternalBoundary,
        inflight: bool,
    }

    let active_probe: Arc<Mutex<Option<CommitProbe>>> = Arc::new(Mutex::new(None));
    let snapshots: Arc<Mutex<Vec<CommitSnapshot>>> = Arc::new(Mutex::new(Vec::new()));

    let probe_ref = Arc::clone(&active_probe);
    let snaps_ref = Arc::clone(&snapshots);
    struct ProbeResetGuard(Arc<Mutex<Option<CommitProbe>>>);
    impl Drop for ProbeResetGuard {
        fn drop(&mut self) {
            *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
    let h = Harness::observing(move |ev| {
        let BusEvent::Domain(DomainEvent::Channels(ChannelsEvent::Space { id, .. })) = ev else {
            return;
        };
        let Some(probe) = probe_ref.lock().unwrap().clone() else {
            return;
        };
        if id.as_str() != probe.target_space_id {
            return;
        }
        let (row, meta, members_page) = probe
            .channels
            .store()
            .read(|r| -> steve_channels::ChannelResult<_> {
                let row = steve_store::channel_spaces::rows::get(r, id.as_str())?
                    .expect("committed space row");
                let meta = space_v2::get_meta(r, id.as_str())?.expect("committed v2 meta");
                let page = steve_store::channel_spaces::members::page(r, id.as_str(), 0, 50)?;
                Ok((row, meta, page))
            })
            .expect("read committed WAL snapshot");
        let inflight = inbound_v2::member_sync_is_inflight(
            &probe.channels,
            &probe.watched_conn,
            &probe.target_space_ext,
        );
        snaps_ref.lock().unwrap().push(CommitSnapshot {
            member_present: members_page.iter().any(|m| m.handle == probe.check_handle),
            members_complete: meta.members_complete,
            human_member_count: meta.human_member_count,
            bot_member_count: meta.bot_member_count,
            verified_conn: row.membership_verified_conn,
            external_boundary: meta.external_boundary,
            inflight,
        });
        probe.release.notify_waiters();
    });
    let _active_probe_guard = ProbeResetGuard(Arc::clone(&active_probe));

    h.seed_owner_and_peer_workspace_accounts();
    let now = h.channels.now();

    let (_own_fake, own_driver) = setup_member_sync_group_driver();
    let (conn_own, own_bound) = h
        .create_registered_conn(ext_ws::ADAPTER, own_driver.clone())
        .await;

    let (_bot_fake, bot_driver) = setup_member_sync_bot_group_driver();
    let (conn_bot, bot_bound) = h
        .create_registered_conn(ext_ws::BOT_ADAPTER, bot_driver.clone())
        .await;

    let two_members = vec![
        human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Owner),
        human_member(DEFAULT_PEER_ID, "Ada", MemberRole::Member),
    ];

    let space_id_of = |conn: &str, ext: &str| {
        h.store()
            .read(|r| -> steve_channels::ChannelResult<String> {
                Ok(spaces::find_as(r, WS, conn, ext, Some("feishu"))?
                    .expect("space exists")
                    .id)
            })
            .unwrap()
    };
    let has_member_handle = |space_id: &str, target_handle: &str| {
        h.store()
            .read(|r| -> steve_channels::ChannelResult<bool> {
                Ok(
                    steve_store::channel_spaces::members::page(r, space_id, 0, 50)?
                        .iter()
                        .any(|m| m.handle == target_handle),
                )
            })
            .unwrap()
    };

    // 4a. `MembershipChanged(Added)` external guest closes the Txn1..Txn2 prune window.
    let oc_gap = "oc_r2_4_gap_group_000000000001";
    own_driver.set_space(
        mk_test_group_meta(oc_gap, "单事务间隙群", None),
        page(two_members.clone(), true),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &own_bound,
        env_msg(
            "ev_r24_seed",
            oc_gap,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "seed gap group",
            true,
            now - 1_000,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert!(
        h.channels
            .sync_space_members_v2(WS, &conn_own, oc_gap)
            .await
            .unwrap()
    );
    assert_eq!(
        h.eval_space(&conn_own, oc_gap).scope,
        AudienceScope::Workspace
    );
    let gap_space_id = space_id_of(&conn_own, oc_gap);

    let (sync_4a, release_4a) = spawn_and_park_uncancelled(
        &h.channels,
        &conn_own,
        &own_bound,
        &own_driver,
        oc_gap,
        false,
    )
    .await;

    let guest_handle = "fake-realm-1:id:ou_r24_guest_1".to_owned();
    snapshots.lock().unwrap().clear();
    *active_probe.lock().unwrap() = Some(CommitProbe {
        target_space_id: gap_space_id.clone(),
        target_space_ext: oc_gap.to_owned(),
        watched_conn: conn_own.clone(),
        check_handle: guest_handle.clone(),
        channels: h.channels.clone(),
        release: release_4a,
    });

    let mut guest = PrincipalRef::human("ou_r24_guest_1", "Guest One");
    guest.kind = PrincipalKind::ExternalGuest;
    guest.is_external = true;
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &own_bound,
        InboundEnvelope {
            event_id: EventId::new("ev_r24_add_guest"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 10),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 10),
            payload: InboundEvent::MembershipChanged(MembershipEvent {
                space_id: RemoteSpaceId::from(oc_gap),
                change: MembershipChangeKind::Added,
                members: vec![SpaceMember {
                    principal: guest,
                    role: MemberRole::Member,
                    joined_at: Some(TimestampMs::new(now + 10)),
                }],
                external_boundary: Some(ExternalBoundary::HasExternal),
                member_count: Some(3),
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    let res_4a = tokio::time::timeout(Duration::from_secs(5), sync_4a)
        .await
        .expect("4a sync joins cleanly")
        .unwrap()
        .unwrap();
    assert_eq!(res_4a, Some(inbound_v2::MemberSyncOutcome::Stale));
    {
        let recorded = snapshots.lock().unwrap();
        assert_eq!(
            recorded.len(),
            1,
            "4a must execute as a single SQLite write transaction: {recorded:?}"
        );
        let s = &recorded[0];
        assert!(
            s.member_present,
            "guest row must already exist on first commit"
        );
        assert!(!s.members_complete);
        assert_eq!(s.human_member_count, None);
        assert_eq!(s.bot_member_count, None);
        assert_eq!(s.verified_conn, None);
        assert_eq!(s.external_boundary, ExternalBoundary::HasExternal);
        assert!(
            !s.inflight,
            "sync must be invalidated inside the same commit"
        );
    }
    assert!(has_member_handle(&gap_space_id, &guest_handle));
    assert_eq!(
        h.eval_space(&conn_own, oc_gap).scope,
        AudienceScope::SpaceOnly
    );

    // 4b. `MembershipChanged(Added)` internal member preserves sticky `HasExternal` on that commit.
    let (sync_4b, release_4b) = spawn_and_park_uncancelled(
        &h.channels,
        &conn_own,
        &own_bound,
        &own_driver,
        oc_gap,
        false,
    )
    .await;

    let bob_handle = "fake-realm-1:id:ou_r24_bob_1".to_owned();
    snapshots.lock().unwrap().clear();
    *active_probe.lock().unwrap() = Some(CommitProbe {
        target_space_id: gap_space_id.clone(),
        target_space_ext: oc_gap.to_owned(),
        watched_conn: conn_own.clone(),
        check_handle: bob_handle.clone(),
        channels: h.channels.clone(),
        release: release_4b,
    });
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &own_bound,
        InboundEnvelope {
            event_id: EventId::new("ev_r24_add_bob"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 20),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 20),
            payload: InboundEvent::MembershipChanged(MembershipEvent {
                space_id: RemoteSpaceId::from(oc_gap),
                change: MembershipChangeKind::Added,
                members: vec![SpaceMember {
                    principal: PrincipalRef::human("ou_r24_bob_1", "Bob"),
                    role: MemberRole::Member,
                    joined_at: Some(TimestampMs::new(now + 20)),
                }],
                external_boundary: None,
                member_count: Some(4),
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    let res_4b = tokio::time::timeout(Duration::from_secs(5), sync_4b)
        .await
        .expect("4b sync joins cleanly")
        .unwrap()
        .unwrap();
    assert_eq!(res_4b, Some(inbound_v2::MemberSyncOutcome::Stale));
    {
        let recorded = snapshots.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        let s = &recorded[0];
        assert!(s.member_present);
        assert!(!s.members_complete);
        assert_eq!(s.verified_conn, None);
        assert_eq!(
            s.external_boundary,
            ExternalBoundary::HasExternal,
            "sticky HasExternal must survive internal Added in single transaction"
        );
        assert!(!s.inflight);
    }
    assert!(has_member_handle(&gap_space_id, &bob_handle));

    // 4c. `MembershipChanged(Removed)` closes the resurrect window in one write transaction.
    let (sync_4c, release_4c) = spawn_and_park_uncancelled(
        &h.channels,
        &conn_own,
        &own_bound,
        &own_driver,
        oc_gap,
        false,
    )
    .await;

    let ada_handle = format!("fake-realm-1:id:{DEFAULT_PEER_ID}");
    snapshots.lock().unwrap().clear();
    *active_probe.lock().unwrap() = Some(CommitProbe {
        target_space_id: gap_space_id.clone(),
        target_space_ext: oc_gap.to_owned(),
        watched_conn: conn_own.clone(),
        check_handle: ada_handle.clone(),
        channels: h.channels.clone(),
        release: release_4c,
    });
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &own_bound,
        InboundEnvelope {
            event_id: EventId::new("ev_r24_rem_ada"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 30),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 30),
            payload: InboundEvent::MembershipChanged(MembershipEvent {
                space_id: RemoteSpaceId::from(oc_gap),
                change: MembershipChangeKind::Removed,
                members: vec![SpaceMember {
                    principal: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                    role: MemberRole::Member,
                    joined_at: None,
                }],
                external_boundary: None,
                member_count: Some(3),
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    let res_4c = tokio::time::timeout(Duration::from_secs(5), sync_4c)
        .await
        .expect("4c sync joins cleanly")
        .unwrap()
        .unwrap();
    assert_eq!(res_4c, Some(inbound_v2::MemberSyncOutcome::Stale));
    {
        let recorded = snapshots.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        let s = &recorded[0];
        assert!(
            !s.member_present,
            "removed Ada row must be absent on commit"
        );
        assert!(!s.members_complete);
        assert_eq!(s.verified_conn, None);
        assert_eq!(s.external_boundary, ExternalBoundary::HasExternal);
        assert!(!s.inflight);
    }
    assert!(!has_member_handle(&gap_space_id, &ada_handle));

    // 4d. Dual-connection shared space (`conn_own` + `conn_bot`) across `MembershipChanged` and
    //     direct `on_space_event(MembersAdded | MembersRemoved)`.
    let oc_shared = "oc_r2_4_shared_gap_00000000002";
    let shared_space_id = h
        .store()
        .write(|w| -> steve_channels::ChannelResult<String> {
            let (sp, _) = spaces::locate_or_create(
                w,
                &NewSpace {
                    ws: WS,
                    system_id: ext_ws::SYSTEM,
                    connection_id: &conn_own,
                    kind: steve_channels::channel::SpaceKind::Group,
                    external_id: oc_shared,
                    name: "共群单事务验证",
                    member_count: 2,
                    bot_count: Some(1),
                    has_external: false,
                    membership_verified_conn: None,
                    participation_mode: steve_types::ParticipationMode::Active,
                    now,
                    platform: Some("feishu"),
                },
            )?;
            registration::see(w, WS, &sp.id, &conn_bot, Some("feishu"), now)?;
            Ok(sp.id)
        })
        .unwrap();
    own_driver.set_space(
        mk_test_group_meta(oc_shared, "共群单事务验证", None),
        page(two_members.clone(), true),
    );
    bot_driver.set_space(
        mk_test_group_meta(oc_shared, "共群单事务验证", None),
        page(two_members.clone(), true),
    );
    assert!(
        h.channels
            .sync_space_members_v2(WS, &conn_own, oc_shared)
            .await
            .unwrap()
    );

    // 4d-i: `MembershipChanged(Added)` arriving on `conn_bot`.
    let (sync_4d1, release_4d1) = spawn_and_park_uncancelled(
        &h.channels,
        &conn_own,
        &own_bound,
        &own_driver,
        oc_shared,
        false,
    )
    .await;

    let guest2_handle = "fake-realm-1:id:ou_r24_shared_guest2".to_owned();
    snapshots.lock().unwrap().clear();
    *active_probe.lock().unwrap() = Some(CommitProbe {
        target_space_id: shared_space_id.clone(),
        target_space_ext: oc_shared.to_owned(),
        watched_conn: conn_own.clone(),
        check_handle: guest2_handle.clone(),
        channels: h.channels.clone(),
        release: release_4d1,
    });
    let mut guest2 = PrincipalRef::human("ou_r24_shared_guest2", "Shared Guest2");
    guest2.kind = PrincipalKind::ExternalGuest;
    guest2.is_external = true;
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bot_bound,
        InboundEnvelope {
            event_id: EventId::new("ev_r24_shared_add"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 40),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 40),
            payload: InboundEvent::MembershipChanged(MembershipEvent {
                space_id: RemoteSpaceId::from(oc_shared),
                change: MembershipChangeKind::Added,
                members: vec![SpaceMember {
                    principal: guest2,
                    role: MemberRole::Member,
                    joined_at: Some(TimestampMs::new(now + 40)),
                }],
                external_boundary: Some(ExternalBoundary::HasExternal),
                member_count: Some(3),
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), sync_4d1)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Some(inbound_v2::MemberSyncOutcome::Stale)
    );
    assert_eq!(snapshots.lock().unwrap().len(), 1);
    assert!(!snapshots.lock().unwrap()[0].inflight);
    assert!(has_member_handle(&shared_space_id, &guest2_handle));

    // 4d-ii: direct `on_space_event(MembersAdded)` & `on_space_event(MembersRemoved)` on `conn_bot`.
    let (sync_4d2, release_4d2) = spawn_and_park_uncancelled(
        &h.channels,
        &conn_own,
        &own_bound,
        &own_driver,
        oc_shared,
        false,
    )
    .await;

    let carol_handle = "fake-realm-1:id:ou_r24_carol".to_owned();
    snapshots.lock().unwrap().clear();
    *active_probe.lock().unwrap() = Some(CommitProbe {
        target_space_id: shared_space_id.clone(),
        target_space_ext: oc_shared.to_owned(),
        watched_conn: conn_own.clone(),
        check_handle: carol_handle.clone(),
        channels: h.channels.clone(),
        release: release_4d2,
    });
    h.channels
        .on_space_event(
            WS,
            &conn_bot,
            steve_channels::channel::SpaceEvent::MembersAdded {
                space_ext_id: oc_shared.to_owned(),
                members: vec![steve_channels::channel::MemberInfo {
                    handle: steve_channels::channel::HandleRef::new(ext_ws::SYSTEM, &carol_handle),
                    aliases: Vec::new(),
                    name: "Carol".to_owned(),
                    avatar_asset_id: None,
                    role: "member".to_owned(),
                    external: false,
                }],
                has_external: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), sync_4d2)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Some(inbound_v2::MemberSyncOutcome::Stale)
    );
    assert_eq!(snapshots.lock().unwrap().len(), 1);
    assert!(!snapshots.lock().unwrap()[0].inflight);
    assert!(has_member_handle(&shared_space_id, &carol_handle));

    let (sync_4d3, release_4d3) = spawn_and_park_uncancelled(
        &h.channels,
        &conn_own,
        &own_bound,
        &own_driver,
        oc_shared,
        false,
    )
    .await;

    snapshots.lock().unwrap().clear();
    *active_probe.lock().unwrap() = Some(CommitProbe {
        target_space_id: shared_space_id.clone(),
        target_space_ext: oc_shared.to_owned(),
        watched_conn: conn_own.clone(),
        check_handle: ada_handle.clone(),
        channels: h.channels.clone(),
        release: release_4d3,
    });
    h.channels
        .on_space_event(
            WS,
            &conn_bot,
            steve_channels::channel::SpaceEvent::MembersRemoved {
                space_ext_id: oc_shared.to_owned(),
                members: vec![steve_channels::channel::HandleRef::new(
                    ext_ws::SYSTEM,
                    &ada_handle,
                )],
                has_external: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), sync_4d3)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Some(inbound_v2::MemberSyncOutcome::Stale)
    );
    assert_eq!(snapshots.lock().unwrap().len(), 1);
    assert!(!snapshots.lock().unwrap()[0].inflight);
    assert!(!has_member_handle(&shared_space_id, &ada_handle));

    // 4e. DM `MembershipChanged(Added)` invalidates `members_complete`, `verified_conn`, and
    //     in-flight DM sync in the same single transaction.
    let oc_dm_gap = "oc_r2_4_dm_gap_000000000000003";
    own_driver.set_space(
        dm_meta(
            oc_dm_gap,
            V2SpaceKind::Direct,
            Some(2),
            Some(2),
            Some(0),
            ExternalBoundary::InternalOnly,
        ),
        page(two_members, true),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &own_bound,
        env_msg(
            "ev_r24_dm_seed",
            oc_dm_gap,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "seed dm gap",
            true,
            now + 50,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert!(
        h.channels
            .sync_space_members_v2(WS, &conn_own, oc_dm_gap)
            .await
            .unwrap()
    );
    let dm_space_id = space_id_of(&conn_own, oc_dm_gap);

    let (sync_4e, release_4e) = spawn_and_park_uncancelled(
        &h.channels,
        &conn_own,
        &own_bound,
        &own_driver,
        oc_dm_gap,
        true,
    )
    .await;

    let dm_extra_handle = "fake-realm-1:id:ou_r24_dm_extra".to_owned();
    snapshots.lock().unwrap().clear();
    *active_probe.lock().unwrap() = Some(CommitProbe {
        target_space_id: dm_space_id.clone(),
        target_space_ext: oc_dm_gap.to_owned(),
        watched_conn: conn_own.clone(),
        check_handle: dm_extra_handle.clone(),
        channels: h.channels.clone(),
        release: release_4e,
    });
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &own_bound,
        InboundEnvelope {
            event_id: EventId::new("ev_r24_dm_add"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 60),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 60),
            payload: InboundEvent::MembershipChanged(MembershipEvent {
                space_id: RemoteSpaceId::from(oc_dm_gap),
                change: MembershipChangeKind::Added,
                members: vec![SpaceMember {
                    principal: PrincipalRef::human("ou_r24_dm_extra", "Extra"),
                    role: MemberRole::Member,
                    joined_at: Some(TimestampMs::new(now + 60)),
                }],
                external_boundary: None,
                member_count: Some(3),
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), sync_4e)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Some(inbound_v2::MemberSyncOutcome::Stale)
    );
    {
        let recorded = snapshots.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        let s = &recorded[0];
        assert!(s.member_present);
        assert!(!s.members_complete);
        assert_eq!(s.verified_conn, None);
        assert!(!s.inflight);
    }
    assert!(has_member_handle(&dm_space_id, &dm_extra_handle));

    // Break observer Arc -> Channels cycle before `Harness` drop (also guarded on panic unwind).
    drop(_active_probe_guard);
}

/// R2-5a regression: (1) a member sync invalidated before `get_space` returns `avatar_asset_id: None`
/// must bail out as `Stale` without stamping the 6 h absent-avatar cooldown; (2) `AvatarChanged`
/// on a shared space invalidates every active connection's `GroupAvatarBackfillCache` revision.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r2_5_stale_get_space_skips_absent_avatar_cooldown() {
    use steve_channels::v2_session::V2_CALL_TIMEOUT;

    let h = Harness::new();
    h.seed_owner_and_peer_workspace_accounts();
    let now = h.channels.now();

    let (_own_fake, own_driver) = setup_member_sync_group_driver();
    let (conn_own, own_bound) = h
        .create_registered_conn(ext_ws::ADAPTER, own_driver.clone())
        .await;
    let (_bot_fake, bot_driver) = setup_member_sync_bot_group_driver();
    let (conn_bot, bot_bound) = h
        .create_registered_conn(ext_ws::BOT_ADAPTER, bot_driver.clone())
        .await;

    let two_members = vec![
        human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Owner),
        human_member(DEFAULT_PEER_ID, "Ada", MemberRole::Member),
    ];

    // 5a-1: Single connection stale at `get_space` via `CapabilitiesChanged` (does NOT bump avatar_rev).
    let oc_stale_abs = "oc_r2_5_stale_absent_000000001";
    own_driver.set_space(
        mk_test_group_meta(oc_stale_abs, "失活无头像群", None),
        page(two_members.clone(), true),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &own_bound,
        env_msg(
            "ev_r25_5a1_seed",
            oc_stale_abs,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "seed named group",
            true,
            now - 1_000,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &own_bound,
        InboundEnvelope {
            event_id: EventId::new("ev_r25_5a1_clear"),
            cursor: None,
            occurred_at: TimestampMs::new(now - 500),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now - 500),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_stale_abs),
                change: SpaceChangeKind::AvatarChanged,
                metadata: None,
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert!(!inbound_v2::group_avatar_backfill_is_suppressed(
        &h.channels,
        &conn_own,
        oc_stale_abs
    ));

    let gs_entered = Arc::new(tokio::sync::Notify::new());
    let gs_release = Arc::new(tokio::sync::Notify::new());
    own_driver.set_get_space_barrier(oc_stale_abs, gs_entered.clone(), gs_release.clone());
    let wait_gs = gs_entered.notified();
    tokio::pin!(wait_gs);
    wait_gs.as_mut().enable();
    let list_before = own_driver.list_members_calls(oc_stale_abs);
    let sync_5a1 = {
        let ch = h.channels.clone();
        let conn = conn_own.clone();
        let bound = own_bound.clone();
        tokio::spawn(async move {
            inbound_v2::run_member_sync_v2_uncancelled_for_test(
                &ch,
                WS,
                &conn,
                &bound,
                oc_stale_abs,
                false,
                V2_CALL_TIMEOUT,
            )
            .await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), wait_gs)
        .await
        .expect("5a1 get_space barrier entered");

    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &own_bound,
        InboundEnvelope {
            event_id: EventId::new("ev_r25_5a1_caps"),
            cursor: None,
            occurred_at: TimestampMs::new(now),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now),
            payload: InboundEvent::CapabilitiesChanged(
                own_bound.effective_hello().capabilities.clone(),
            ),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();

    own_driver.clear_get_space_barrier(oc_stale_abs);
    gs_release.notify_waiters();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), sync_5a1)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Some(inbound_v2::MemberSyncOutcome::Stale)
    );
    assert_eq!(
        own_driver.list_members_calls(oc_stale_abs),
        list_before,
        "stale get_space result must skip list_members RPCs"
    );
    assert!(
        !inbound_v2::group_avatar_backfill_is_suppressed(&h.channels, &conn_own, oc_stale_abs),
        "stale get_space(None) must never stamp 6 h absent cooldown"
    );

    own_driver.set_space(
        mk_test_group_meta(oc_stale_abs, "失活无头像群", Some("ast_r25_recovered")),
        page(two_members.clone(), true),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &own_bound,
        env_msg(
            "ev_r25_5a1_backfill",
            oc_stale_abs,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "trigger avatar backfill",
            false,
            now + 10,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    eventually("5a1 recovers avatar without 6 h cooldown", || async {
        h.v2_meta(&conn_own, oc_stale_abs)
            .and_then(|m| m.avatar_asset_id)
            .as_deref()
            == Some("ast_r25_recovered")
    })
    .await;

    // 5a-2: Dual-connection shared space `AvatarChanged(None)` on `conn_bot` invalidates
    //       in-flight `get_space(None)` revision on `conn_own`.
    let oc_shared_av = "oc_r2_5_shared_av_000000000002";
    h.store()
        .write(|w| -> steve_channels::ChannelResult<()> {
            let (sp, _) = spaces::locate_or_create(
                w,
                &NewSpace {
                    ws: WS,
                    system_id: ext_ws::SYSTEM,
                    connection_id: &conn_own,
                    kind: steve_channels::channel::SpaceKind::Group,
                    external_id: oc_shared_av,
                    name: "共群无头像校验",
                    member_count: 2,
                    bot_count: Some(1),
                    has_external: false,
                    membership_verified_conn: None,
                    participation_mode: steve_types::ParticipationMode::Active,
                    now,
                    platform: Some("feishu"),
                },
            )?;
            registration::see(w, WS, &sp.id, &conn_bot, Some("feishu"), now)?;
            Ok(())
        })
        .unwrap();
    own_driver.set_space(
        mk_test_group_meta(oc_shared_av, "共群无头像校验", None),
        page(two_members.clone(), true),
    );
    bot_driver.set_space(
        mk_test_group_meta(oc_shared_av, "共群无头像校验", None),
        page(two_members.clone(), true),
    );

    let gs2_entered = Arc::new(tokio::sync::Notify::new());
    let gs2_release = Arc::new(tokio::sync::Notify::new());
    own_driver.set_get_space_barrier(oc_shared_av, gs2_entered.clone(), gs2_release.clone());
    let wait_gs2 = gs2_entered.notified();
    tokio::pin!(wait_gs2);
    wait_gs2.as_mut().enable();
    let sync_5a2 = {
        let ch = h.channels.clone();
        let conn = conn_own.clone();
        let bound = own_bound.clone();
        tokio::spawn(async move {
            inbound_v2::run_member_sync_v2_uncancelled_for_test(
                &ch,
                WS,
                &conn,
                &bound,
                oc_shared_av,
                false,
                V2_CALL_TIMEOUT,
            )
            .await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), wait_gs2)
        .await
        .expect("5a2 get_space barrier entered");

    own_driver.set_space(
        mk_test_group_meta(oc_shared_av, "共群无头像校验", Some("ast_shared_av_new")),
        page(two_members, true),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bot_bound,
        InboundEnvelope {
            event_id: EventId::new("ev_r25_5a2_bot_av"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 20),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 20),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_shared_av),
                change: SpaceChangeKind::AvatarChanged,
                metadata: None,
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();

    own_driver.clear_get_space_barrier(oc_shared_av);
    gs2_release.notify_waiters();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), sync_5a2)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Some(inbound_v2::MemberSyncOutcome::Complete)
    );
    assert!(
        !inbound_v2::group_avatar_backfill_is_suppressed(&h.channels, &conn_own, oc_shared_av),
        "bot-received AvatarChanged(None) must keep conn_own out of 6 h absent cooldown"
    );

    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &own_bound,
        env_msg(
            "ev_r25_5a2_msg",
            oc_shared_av,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "backfill shared avatar",
            false,
            now + 30,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    eventually("5a2 backfills shared avatar on conn_own", || async {
        h.v2_meta(&conn_own, oc_shared_av)
            .and_then(|m| m.avatar_asset_id)
            .as_deref()
            == Some("ast_shared_av_new")
    })
    .await;
}

/// R2-5b regression: a cold-start member sync (`initial_name.is_none()`, `initial_avatar == None`)
/// compares `cur_avatar != initial_avatar` unconditionally so a concurrently created space row's
/// newer `avatar_asset_id` is never rolled back to pre-pagination metadata, while still filling an
/// absent avatar when the concurrent row has `avatar_asset_id == None`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r2_5_cold_start_sync_without_initial_row_preserves_concurrent_avatar() {
    use steve_channels::v2_session::V2_CALL_TIMEOUT;

    let h = Harness::new();
    h.seed_owner_and_peer_workspace_accounts();
    let (_fake, driver) = setup_member_sync_group_driver();
    let (conn, bound) = h
        .create_registered_conn(ext_ws::ADAPTER, driver.clone())
        .await;
    let now = h.channels.now();
    let two_members = vec![
        human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Owner),
        human_member(DEFAULT_PEER_ID, "Ada", MemberRole::Member),
    ];

    async fn spawn_and_park_cold_sync(
        channels: &Channels,
        conn: &str,
        driver: &ScriptedDmDriver,
        space_ext: &str,
    ) -> (
        tokio::task::JoinHandle<steve_channels::ChannelResult<bool>>,
        Arc<tokio::sync::Notify>,
    ) {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        driver.set_list_members_barrier(space_ext, entered.clone(), release.clone());
        let wait = entered.notified();
        tokio::pin!(wait);
        wait.as_mut().enable();
        let ch = channels.clone();
        let c = conn.to_owned();
        let space = space_ext.to_owned();
        let handle = tokio::spawn(async move { ch.sync_space_members_v2(WS, &c, &space).await });
        tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .expect("cold-start sync parked in list_members");
        driver.clear_list_members_barrier(space_ext);
        (handle, release)
    }

    // 5b-1: Concurrent space creation with `ast_cold_newer` while sync started before row existed.
    let oc_cold_roll = "oc_r2_5_cold_roll_00000000001";
    assert!(h.v2_meta(&conn, oc_cold_roll).is_none());
    driver.set_space(
        mk_test_group_meta(oc_cold_roll, "冷启动回滚群", Some("ast_cold_old")),
        page(two_members.clone(), true),
    );
    let (sync_1, release_1) =
        spawn_and_park_cold_sync(&h.channels, &conn, &driver, oc_cold_roll).await;

    driver.set_space(
        mk_test_group_meta(oc_cold_roll, "冷启动回滚群", Some("ast_cold_newer")),
        page(two_members.clone(), true),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_r25_5b1_create",
            oc_cold_roll,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "create row with newer avatar",
            true,
            now,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert_eq!(
        h.v2_meta(&conn, oc_cold_roll)
            .and_then(|m| m.avatar_asset_id)
            .as_deref(),
        Some("ast_cold_newer")
    );

    release_1.notify_waiters();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), sync_1)
            .await
            .expect("5b-1 sync joins")
            .unwrap()
            .unwrap()
    );
    assert_eq!(
        h.v2_meta(&conn, oc_cold_roll)
            .and_then(|m| m.avatar_asset_id)
            .as_deref(),
        Some("ast_cold_newer"),
        "cold-start member sync without initial DB row must never roll back ast_cold_newer"
    );
    assert_eq!(
        h.eval_space(&conn, oc_cold_roll).scope,
        AudienceScope::Workspace
    );

    // 5b-2: Concurrent space creation with `None` avatar must still receive the fetched avatar.
    let oc_cold_fill = "oc_r2_5_cold_fill_00000000002";
    assert!(h.v2_meta(&conn, oc_cold_fill).is_none());
    driver.set_space(
        mk_test_group_meta(oc_cold_fill, "冷启动补齐群", Some("ast_cold_fetched")),
        page(two_members.clone(), true),
    );
    let (sync_2, release_2) =
        spawn_and_park_cold_sync(&h.channels, &conn, &driver, oc_cold_fill).await;

    driver.set_space(
        mk_test_group_meta(oc_cold_fill, "冷启动补齐群", None),
        page(two_members, true),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        env_msg(
            "ev_r25_5b2_create",
            oc_cold_fill,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "create row without avatar",
            true,
            now + 10,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert_eq!(
        h.v2_meta(&conn, oc_cold_fill)
            .and_then(|m| m.avatar_asset_id),
        None
    );

    release_2.notify_waiters();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), sync_2)
            .await
            .expect("5b-2 sync joins")
            .unwrap()
            .unwrap()
    );
    assert_eq!(
        h.v2_meta(&conn, oc_cold_fill)
            .and_then(|m| m.avatar_asset_id)
            .as_deref(),
        Some("ast_cold_fetched"),
        "cold-start member sync must still backfill avatar when concurrent row has None"
    );
}

/// R3-N2 regression: aborting a standalone `v2_session::run_v2_session` task must unregister the
/// driver and invalidate in-flight member syncs synchronously inside `SessionExitGuard::drop`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r3_n2_aborted_v2_session_drop_guard_invalidates_member_sync() {
    let h = Harness::new();
    h.seed_owner_and_peer_workspace_accounts();
    let (fake, driver) = setup_member_sync_group_driver();
    let two_members = vec![
        human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Owner),
        human_member(DEFAULT_PEER_ID, "Ada", MemberRole::Member),
    ];
    let oc_abort = "oc_r3_n2_abort_guard_000000001";
    driver.set_space(
        mk_test_group_meta(oc_abort, "会话强杀清理群", None),
        page(two_members, true),
    );
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    driver.set_list_members_barrier(oc_abort, entered.clone(), release.clone());
    let wait = entered.notified();
    tokio::pin!(wait);
    wait.as_mut().enable();

    let (conn_sess, _) = h
        .create_registered_conn(ext_ws::ADAPTER, driver.clone())
        .await;
    h.channels.drivers().unregister(&conn_sess);

    let sess_cancel = tokio_util::sync::CancellationToken::new();
    let cfg = v2_session::V2SessionConfig {
        reconnect_base: Duration::from_millis(20),
        reconnect_max: Duration::from_millis(80),
        call_timeout: Duration::from_secs(5),
        gap_page_limit: 50,
        gap_max_pages: 3,
        gap_max_spaces: 10,
        ..v2_session::V2SessionConfig::default()
    };
    let sess_task = tokio::spawn(v2_session::run_v2_session(
        h.channels.clone(),
        WS.to_owned(),
        conn_sess.clone(),
        driver.clone(),
        cfg,
        sess_cancel,
    ));
    eventually("v2_session registers driver and subscribes", || async {
        h.channels.drivers().get(&conn_sess).is_some() && fake.subscriber_count() > 0
    })
    .await;

    fake.inject_message(
        RemoteSpaceId::from(oc_abort),
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("trigger before abort"),
        None,
        None,
    );
    tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .expect("member sync parked in list_members");
    assert!(inbound_v2::member_sync_is_inflight(
        &h.channels,
        &conn_sess,
        oc_abort
    ));

    sess_task.abort();
    let join_err = sess_task
        .await
        .expect_err("aborted task must return JoinError::Cancelled");
    assert!(join_err.is_cancelled());
    assert!(
        h.channels.drivers().get(&conn_sess).is_none(),
        "SessionExitGuard::drop must unregister driver on abort"
    );
    assert!(
        !inbound_v2::member_sync_is_inflight(&h.channels, &conn_sess, oc_abort),
        "SessionExitGuard::drop must invalidate in-flight member sync on abort"
    );

    driver.clear_list_members_barrier(oc_abort);
    release.notify_waiters();
    eventually("aborted session sync drains", || async {
        driver.active_list_members() == 0
    })
    .await;
    assert!(
        h.v2_meta(&conn_sess, oc_abort)
            .is_none_or(|m| !m.members_complete),
        "in-flight sync from aborted session must never commit members_complete"
    );
    assert_eq!(
        h.eval_space(&conn_sess, oc_abort).scope,
        AudienceScope::SpaceOnly
    );
}

/// S1 regression: (a) a peer connection's `SpaceUpdated(Joined, metadata: None)` on a shared group
/// must clear every active connection's absent-avatar cooldown so other connections do not wait
/// 6 hours before backfilling; (b) `SpaceUpdated(Renamed)` only invalidates absent-avatar cooldowns
/// when it actually introduces a new sanitized `avatar_asset_id`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s1_shared_space_joined_without_metadata_clears_peer_avatar_cooldown() {
    use steve_channels::v2_session::V2_CALL_TIMEOUT;

    let h = Harness::new();
    h.seed_owner_and_peer_workspace_accounts();
    let now = h.channels.now();

    let (_own_fake, own_driver) = setup_member_sync_group_driver();
    let (conn_own, own_bound) = h
        .create_registered_conn(ext_ws::ADAPTER, own_driver.clone())
        .await;
    let (_bot_fake, bot_driver) = setup_member_sync_bot_group_driver();
    let (conn_bot, bot_bound) = h
        .create_registered_conn(ext_ws::BOT_ADAPTER, bot_driver.clone())
        .await;

    let two_members = vec![
        human_member(DEFAULT_OWNER_ID, "Owner", MemberRole::Owner),
        human_member(DEFAULT_PEER_ID, "Ada", MemberRole::Member),
    ];

    // Sub-case A: `Joined` without `metadata` on `conn_bot` must clear `conn_own`'s 6 h absent
    // avatar cooldown in the same `space_joined` SQLite write transaction.
    let oc_s1_joined = "oc_s1_joined_shared_000000001";
    h.store()
        .write(|w| -> steve_channels::ChannelResult<()> {
            let (sp, _) = spaces::locate_or_create(
                w,
                &NewSpace {
                    ws: WS,
                    system_id: ext_ws::SYSTEM,
                    connection_id: &conn_own,
                    kind: steve_channels::channel::SpaceKind::Group,
                    external_id: oc_s1_joined,
                    name: "共群加入清冷却",
                    member_count: 2,
                    bot_count: Some(1),
                    has_external: false,
                    membership_verified_conn: None,
                    participation_mode: steve_types::ParticipationMode::Active,
                    now,
                    platform: Some("feishu"),
                },
            )?;
            registration::see(w, WS, &sp.id, &conn_bot, Some("feishu"), now)?;
            Ok(())
        })
        .unwrap();
    own_driver.set_space(
        mk_test_group_meta(oc_s1_joined, "共群加入清冷却", None),
        page(two_members.clone(), true),
    );
    bot_driver.set_space(
        mk_test_group_meta(oc_s1_joined, "共群加入清冷却", None),
        page(two_members.clone(), true),
    );

    assert_eq!(
        inbound_v2::run_member_sync_v2_uncancelled_for_test(
            &h.channels,
            WS,
            &conn_own,
            &own_bound,
            oc_s1_joined,
            false,
            V2_CALL_TIMEOUT,
        )
        .await
        .unwrap(),
        Some(inbound_v2::MemberSyncOutcome::Complete)
    );
    assert!(
        inbound_v2::group_avatar_backfill_is_suppressed(&h.channels, &conn_own, oc_s1_joined),
        "conn_own must start in 6 h absent-avatar cooldown"
    );

    // Update ONLY `own_driver` so `bot_driver`'s follow-up sync inside `SpaceChangeKind::Joined`
    // continues to observe no avatar.
    own_driver.set_space(
        mk_test_group_meta(oc_s1_joined, "共群加入清冷却", Some("ast_s1_joined_new")),
        page(two_members.clone(), true),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bot_bound,
        InboundEnvelope {
            event_id: EventId::new("ev_s1_bot_joined_no_meta"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 10),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 10),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_s1_joined),
                change: SpaceChangeKind::Joined,
                metadata: None,
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert!(
        !inbound_v2::group_avatar_backfill_is_suppressed(&h.channels, &conn_own, oc_s1_joined),
        "bot-received Joined(metadata: None) must clear conn_own absent-avatar cooldown"
    );

    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &own_bound,
        env_msg(
            "ev_s1_own_msg",
            oc_s1_joined,
            PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
            ActorOrigin::Peer,
            "backfill after peer joined",
            false,
            now + 20,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    eventually(
        "s1 backfills shared avatar on conn_own after peer Joined",
        || async {
            h.v2_meta(&conn_own, oc_s1_joined)
                .and_then(|m| m.avatar_asset_id)
                .as_deref()
                == Some("ast_s1_joined_new")
        },
    )
    .await;

    // Sub-case B: `Renamed` without a new avatar preserves cooldown; `Renamed` carrying a new
    // sanitized `avatar_asset_id` clears peer cooldowns immediately.
    let oc_s1_rename = "oc_s1_rename_shared_000000002";
    h.store()
        .write(|w| -> steve_channels::ChannelResult<()> {
            let (sp, _) = spaces::locate_or_create(
                w,
                &NewSpace {
                    ws: WS,
                    system_id: ext_ws::SYSTEM,
                    connection_id: &conn_own,
                    kind: steve_channels::channel::SpaceKind::Group,
                    external_id: oc_s1_rename,
                    name: "共群改名校验",
                    member_count: 2,
                    bot_count: Some(1),
                    has_external: false,
                    membership_verified_conn: None,
                    participation_mode: steve_types::ParticipationMode::Active,
                    now,
                    platform: Some("feishu"),
                },
            )?;
            registration::see(w, WS, &sp.id, &conn_bot, Some("feishu"), now)?;
            Ok(())
        })
        .unwrap();
    own_driver.set_space(
        mk_test_group_meta(oc_s1_rename, "共群改名校验", None),
        page(two_members.clone(), true),
    );
    bot_driver.set_space(
        mk_test_group_meta(oc_s1_rename, "共群改名校验", None),
        page(two_members.clone(), true),
    );
    assert_eq!(
        inbound_v2::run_member_sync_v2_uncancelled_for_test(
            &h.channels,
            WS,
            &conn_own,
            &own_bound,
            oc_s1_rename,
            false,
            V2_CALL_TIMEOUT,
        )
        .await
        .unwrap(),
        Some(inbound_v2::MemberSyncOutcome::Complete)
    );
    assert!(inbound_v2::group_avatar_backfill_is_suppressed(
        &h.channels,
        &conn_own,
        oc_s1_rename
    ));

    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bot_bound,
        InboundEnvelope {
            event_id: EventId::new("ev_s1_renamed_no_avatar"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 30),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 30),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_s1_rename),
                change: SpaceChangeKind::Renamed,
                metadata: Some(mk_test_group_meta(oc_s1_rename, "改名无头像", None)),
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert!(
        inbound_v2::group_avatar_backfill_is_suppressed(&h.channels, &conn_own, oc_s1_rename),
        "pure Renamed without avatar must preserve conn_own cooldown"
    );

    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bot_bound,
        InboundEnvelope {
            event_id: EventId::new("ev_s1_renamed_with_avatar"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 40),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 40),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_s1_rename),
                change: SpaceChangeKind::Renamed,
                metadata: Some(mk_test_group_meta(
                    oc_s1_rename,
                    "改名带新头像",
                    Some("ast_s1_renamed_new"),
                )),
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert!(
        !inbound_v2::group_avatar_backfill_is_suppressed(&h.channels, &conn_own, oc_s1_rename),
        "bot-received Renamed with new avatar_asset_id must clear conn_own absent-avatar cooldown"
    );
    assert_eq!(
        h.v2_meta(&conn_own, oc_s1_rename)
            .and_then(|m| m.avatar_asset_id)
            .as_deref(),
        Some("ast_s1_renamed_new")
    );

    // Sub-case C (R3 / N4): an empty-name `Renamed` carrying a new sanitized `avatar_asset_id`
    // must clear `space_prefetch` cooldown on the receiving connection, whereas an empty-name
    // `Renamed` without a new avatar must preserve it.
    let oc_s1_prefetch = "oc_s1_renamed_prefetch_0000001";
    h.store()
        .write(|w| -> steve_channels::ChannelResult<()> {
            let (sp, _) = spaces::locate_or_create(
                w,
                &NewSpace {
                    ws: WS,
                    system_id: ext_ws::SYSTEM,
                    connection_id: &conn_bot,
                    kind: steve_channels::channel::SpaceKind::Group,
                    external_id: oc_s1_prefetch,
                    name: "",
                    member_count: 2,
                    bot_count: Some(1),
                    has_external: false,
                    membership_verified_conn: Some(&conn_bot),
                    participation_mode: steve_types::ParticipationMode::Active,
                    now,
                    platform: Some("feishu"),
                },
            )?;
            let _ = sp;
            Ok(())
        })
        .unwrap();
    bot_driver.set_space(
        mk_test_group_meta(oc_s1_prefetch, "", None),
        page(two_members.clone(), true),
    );
    let peer = PrincipalRef::human(DEFAULT_PEER_ID, "Ada");
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bot_bound,
        env_msg(
            "ev_s1_pf_1",
            oc_s1_prefetch,
            peer.clone(),
            ActorOrigin::Peer,
            "prefetch seed",
            false,
            now + 50,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert_eq!(bot_driver.get_space_calls(oc_s1_prefetch), 1);

    // Second message while cached empty-name cooldown is active must not call `get_space` again.
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bot_bound,
        env_msg(
            "ev_s1_pf_2",
            oc_s1_prefetch,
            peer.clone(),
            ActorOrigin::Peer,
            "prefetch suppressed",
            false,
            now + 60,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert_eq!(
        bot_driver.get_space_calls(oc_s1_prefetch),
        1,
        "unnamed space prefetch must stay suppressed during cooldown"
    );

    // Empty-name `Renamed` without a new avatar must keep `space_prefetch` cooldown intact.
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bot_bound,
        InboundEnvelope {
            event_id: EventId::new("ev_s1_pf_renamed_no_avatar"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 65),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 65),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_s1_prefetch),
                change: SpaceChangeKind::Renamed,
                metadata: Some(mk_test_group_meta(oc_s1_prefetch, "", None)),
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bot_bound,
        env_msg(
            "ev_s1_pf_3",
            oc_s1_prefetch,
            peer.clone(),
            ActorOrigin::Peer,
            "still suppressed after avatarless empty Renamed",
            false,
            now + 70,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert_eq!(
        bot_driver.get_space_calls(oc_s1_prefetch),
        1,
        "empty-name Renamed without new avatar must preserve space_prefetch cooldown"
    );

    // Empty-name `Renamed` with a new sanitized avatar must clear `space_prefetch` cooldown so the
    // next inbound message performs a fresh `get_space` call.
    bot_driver.set_space(
        mk_test_group_meta(oc_s1_prefetch, "", Some("ast_s1_pf_new")),
        page(two_members, true),
    );
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bot_bound,
        InboundEnvelope {
            event_id: EventId::new("ev_s1_pf_renamed_with_avatar"),
            cursor: None,
            occurred_at: TimestampMs::new(now + 75),
            time_precision_ms: 1,
            received_at: TimestampMs::new(now + 75),
            payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::from(oc_s1_prefetch),
                change: SpaceChangeKind::Renamed,
                metadata: Some(mk_test_group_meta(
                    oc_s1_prefetch,
                    "",
                    Some("ast_s1_pf_new"),
                )),
            }),
        },
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bot_bound,
        env_msg(
            "ev_s1_pf_4",
            oc_s1_prefetch,
            peer,
            ActorOrigin::Peer,
            "refetch after empty Renamed with new avatar",
            false,
            now + 80,
        ),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert_eq!(
        bot_driver.get_space_calls(oc_s1_prefetch),
        2,
        "empty-name Renamed with new avatar_asset_id must clear space_prefetch cooldown"
    );
}

/// S2 regression: if an older `v2_session::run_v2_session` task unwinds and drops its
/// `SessionExitGuard` AFTER a replacement `BoundDriver` has been registered for the same
/// `connection_id`, `unregister_if` (`Arc::ptr_eq`) must preserve the replacement driver.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s2_stale_session_exit_guard_preserves_replacement_driver() {
    use steve_channels::v2_session::V2_CALL_TIMEOUT;

    let h = Harness::new();
    h.seed_owner_and_peer_workspace_accounts();
    let (fake_old, driver_old) = setup_member_sync_group_driver();
    let (_fake_new, driver_new) = setup_member_sync_group_driver();

    let (conn_sess, _) = h
        .create_registered_conn(ext_ws::ADAPTER, driver_old.clone())
        .await;
    h.channels.drivers().unregister(&conn_sess);

    let sess_cancel = tokio_util::sync::CancellationToken::new();
    let cfg = v2_session::V2SessionConfig {
        reconnect_base: Duration::from_millis(20),
        reconnect_max: Duration::from_millis(80),
        call_timeout: Duration::from_secs(5),
        gap_page_limit: 50,
        gap_max_pages: 3,
        gap_max_spaces: 10,
        ..v2_session::V2SessionConfig::default()
    };
    let sess_old = tokio::spawn(v2_session::run_v2_session(
        h.channels.clone(),
        WS.to_owned(),
        conn_sess.clone(),
        driver_old.clone(),
        cfg,
        sess_cancel,
    ));
    eventually("old v2_session registers driver and subscribes", || async {
        h.channels.drivers().get(&conn_sess).is_some() && fake_old.subscriber_count() > 0
    })
    .await;
    let old_bound = h.channels.drivers().get(&conn_sess).unwrap();

    // Register a replacement driver for the same connection_id BEFORE the old session exits.
    let new_bound = v2_session::register_v2_driver(
        &h.channels,
        WS,
        &conn_sess,
        driver_new.clone(),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();
    assert!(!Arc::ptr_eq(&old_bound, &new_bound));
    assert!(Arc::ptr_eq(
        &h.channels.drivers().get(&conn_sess).unwrap(),
        &new_bound
    ));

    // Aborting the old session drops its `SessionExitGuard`; it must not evict `new_bound`.
    sess_old.abort();
    let join_err = sess_old
        .await
        .expect_err("aborted task must return JoinError::Cancelled");
    assert!(join_err.is_cancelled());

    let current = h
        .channels
        .drivers()
        .get(&conn_sess)
        .expect("old SessionExitGuard::drop must not unregister newer replacement driver");
    assert!(
        Arc::ptr_eq(&current, &new_bound),
        "registry slot must retain the replacement BoundDriver instance"
    );

    assert!(
        h.channels
            .drivers()
            .unregister_if(&conn_sess, &old_bound)
            .is_none(),
        "unregister_if with stale BoundDriver pointer must leave replacement intact"
    );
    assert!(
        h.channels
            .drivers()
            .get(&conn_sess)
            .is_some_and(|cur| Arc::ptr_eq(&cur, &new_bound))
    );
    let removed = h.channels.drivers().unregister_if(&conn_sess, &new_bound);
    assert!(removed.is_some_and(|cur| Arc::ptr_eq(&cur, &new_bound)));
    assert!(h.channels.drivers().get(&conn_sess).is_none());
}

fn v2_test_session_cfg() -> v2_session::V2SessionConfig {
    v2_session::V2SessionConfig {
        reconnect_base: Duration::from_millis(20),
        reconnect_max: Duration::from_millis(80),
        call_timeout: Duration::from_secs(5),
        gap_page_limit: 50,
        gap_max_pages: 3,
        gap_max_spaces: 10,
        ..v2_session::V2SessionConfig::default()
    }
}

async fn seed_active_live_turn_and_prompts(
    ch: &Channels,
    bound: &steve_channels::drivers::BoundDriver,
    conn: &str,
    prefix: &str,
    now: i64,
) -> (
    steve_channel_api::TurnId,
    String,
    String,
    tokio_util::sync::CancellationToken,
) {
    use steve_channel_api::{
        DEFAULT_HUMAN_INPUT_TIMEOUT_SECS, HumanInputOption, HumanInputQuestion, IdempotencyKey,
        OutboundTarget, PromptRequestId, TurnId,
    };
    use steve_channels::fake::v2::DEFAULT_GROUP_SPACE;
    use steve_channels::live_turn::{
        BotPlacementPolicy, OpenBotTurnParams, PendingDecisionKind, SendApprovalParams,
        SendHumanInputParams,
    };

    let turn_id = TurnId::new(format!("turn_{prefix}"));
    let apr_dec = format!("dec_apr_{prefix}");
    let inp_dec = format!("dec_inp_{prefix}");
    let hub_space = format!("spc_{prefix}");

    ch.live_turns()
        .open_bot_turn(
            bound,
            None,
            OpenBotTurnParams {
                turn_id: turn_id.clone(),
                idempotency_key: IdempotencyKey::new(format!("{prefix}-open")),
                workspace_id: WS.to_owned(),
                connection_id: conn.to_owned(),
                hub_space_id: hub_space.clone(),
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: V2SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: None,
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                task_id: Some(format!("item_{prefix}")),
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: Some("zh-CN".to_owned()),
            },
            now,
        )
        .await
        .unwrap();

    ch.live_turns()
        .send_approval_prompt(
            bound,
            None,
            SendApprovalParams {
                request_id: PromptRequestId::new(format!("apr_{prefix}")),
                idempotency_key: IdempotencyKey::new(format!("{prefix}-apr")),
                decision_id: Some(apr_dec.clone()),
                turn_id: Some(turn_id.clone()),
                workspace_id: WS.to_owned(),
                connection_id: conn.to_owned(),
                hub_space_id: hub_space.clone(),
                target: OutboundTarget::main_timeline(DEFAULT_GROUP_SPACE),
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                tool_name: "shell.exec".to_owned(),
                reason: "Run check".to_owned(),
                rule_note: None,
                locale: Some("zh-CN".to_owned()),
            },
            now,
        )
        .await
        .unwrap();

    ch.live_turns()
        .send_human_input_prompt(
            bound,
            None,
            SendHumanInputParams {
                request_id: PromptRequestId::new(format!("inp_{prefix}")),
                idempotency_key: IdempotencyKey::new(format!("{prefix}-inp")),
                decision_id: Some(inp_dec.clone()),
                turn_id: Some(turn_id.clone()),
                workspace_id: WS.to_owned(),
                connection_id: conn.to_owned(),
                hub_space_id: hub_space,
                target: OutboundTarget::main_timeline(DEFAULT_GROUP_SPACE),
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                title: Some("Target".to_owned()),
                questions: vec![HumanInputQuestion {
                    id: "env".to_owned(),
                    prompt: "Which env?".to_owned(),
                    options: vec![
                        HumanInputOption {
                            value: "staging".to_owned(),
                            label: "Staging".to_owned(),
                            description: None,
                        },
                        HumanInputOption {
                            value: "prod".to_owned(),
                            label: "Production".to_owned(),
                            description: None,
                        },
                    ],
                    multi_select: false,
                    allow_free_text: true,
                    required: true,
                }],
                timeout_secs: DEFAULT_HUMAN_INPUT_TIMEOUT_SECS,
                locale: Some("zh-CN".to_owned()),
            },
            now,
        )
        .await
        .unwrap();

    let cancel_tok = ch
        .live_turns()
        .cancel_token(&turn_id)
        .expect("active turn cancel token");
    assert!(ch.live_turns().active_turn_ids().contains(&turn_id));
    assert!(!cancel_tok.is_cancelled());
    assert_eq!(
        ch.live_turns().pending_decision_target(&apr_dec),
        Some((PendingDecisionKind::Approval, conn.to_owned()))
    );
    assert_eq!(
        ch.live_turns().pending_decision_target(&inp_dec),
        Some((PendingDecisionKind::HumanInput, conn.to_owned()))
    );
    (turn_id, apr_dec, inp_dec, cancel_tok)
}

/// M1 regression: when an older `v2_session::run_v2_session` task unwinds and drops its
/// `SessionExitGuard` AFTER a replacement session has registered AND opened an active live turn
/// + approval/human-input prompts, `SessionExitGuard::drop` must preserve the replacement
/// session's live turn, cancel token, approval, and human-input state.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m1_stale_session_exit_guard_preserves_replacement_live_turns() {
    use steve_channels::live_turn::PendingDecisionKind;

    let h = Harness::new();
    h.seed_owner_and_peer_workspace_accounts();
    let now = h.channels.now();
    let (fake_old, driver_old) = setup_member_sync_bot_group_driver();
    let (fake_new, driver_new) = setup_member_sync_bot_group_driver();

    let (conn_bot, _) = h
        .create_registered_conn(ext_ws::BOT_ADAPTER, driver_old.clone())
        .await;
    h.channels.drivers().unregister(&conn_bot);

    let cancel_old = tokio_util::sync::CancellationToken::new();
    let sess_old = tokio::spawn(v2_session::run_v2_session(
        h.channels.clone(),
        WS.to_owned(),
        conn_bot.clone(),
        driver_old.clone(),
        v2_test_session_cfg(),
        cancel_old,
    ));
    eventually(
        "old bot session registers driver and subscribes",
        || async {
            h.channels.drivers().get(&conn_bot).is_some() && fake_old.subscriber_count() > 0
        },
    )
    .await;
    let old_bound = h.channels.drivers().get(&conn_bot).unwrap();

    let cancel_new = tokio_util::sync::CancellationToken::new();
    let sess_new = tokio::spawn(v2_session::run_v2_session(
        h.channels.clone(),
        WS.to_owned(),
        conn_bot.clone(),
        driver_new.clone(),
        v2_test_session_cfg(),
        cancel_new,
    ));
    eventually(
        "replacement bot session supersedes driver and subscribes",
        || async {
            h.channels
                .drivers()
                .get(&conn_bot)
                .is_some_and(|cur| !Arc::ptr_eq(&cur, &old_bound))
                && fake_new.subscriber_count() > 0
        },
    )
    .await;
    let new_bound = h.channels.drivers().get(&conn_bot).unwrap();

    let (turn_b, apr_b, inp_b, turn_cancel) =
        seed_active_live_turn_and_prompts(&h.channels, &new_bound, &conn_bot, "m1_b", now).await;

    sess_old.abort();
    assert!(sess_old.await.unwrap_err().is_cancelled());

    assert!(
        h.channels
            .drivers()
            .get(&conn_bot)
            .is_some_and(|cur| Arc::ptr_eq(&cur, &new_bound)),
        "replacement BoundDriver must remain registered after old guard drop"
    );
    assert!(
        h.channels.live_turns().active_turn_ids().contains(&turn_b),
        "stale SessionExitGuard::drop must preserve replacement active live turn"
    );
    assert!(
        !turn_cancel.is_cancelled(),
        "stale SessionExitGuard::drop must not cancel replacement turn token"
    );
    assert_eq!(
        h.channels.live_turns().pending_decision_target(&apr_b),
        Some((PendingDecisionKind::Approval, conn_bot.clone())),
        "stale SessionExitGuard::drop must preserve replacement approval prompt"
    );
    assert_eq!(
        h.channels.live_turns().pending_decision_target(&inp_b),
        Some((PendingDecisionKind::HumanInput, conn_bot.clone())),
        "stale SessionExitGuard::drop must preserve replacement human-input prompt"
    );

    sess_new.abort();
    assert!(sess_new.await.unwrap_err().is_cancelled());
    assert!(h.channels.drivers().get(&conn_bot).is_none());
    assert!(!h.channels.live_turns().active_turn_ids().contains(&turn_b));
    assert!(turn_cancel.is_cancelled());
    assert!(!h.channels.live_turns().has_pending_decision(&apr_b));
    assert!(!h.channels.live_turns().has_pending_decision(&inp_b));
}

/// M2 regression: aborting while `register_v2_driver` is suspended in
/// `configure_capabilities().await` must roll back `BoundDriver` cleanly (without leaving a leaked
/// driver in `DriverRegistry`), while using `unregister_if` so a concurrent replacement driver is
/// preserved. Also verifies `set_enabled_capabilities` takes effect before the slot becomes visible.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m2_abort_during_configure_capabilities_rolls_back_driver() {
    use steve_channel_api::DirectorySpec;
    use steve_channels::v2_session::V2_CALL_TIMEOUT;

    let h = Harness::new();
    h.seed_owner_and_peer_workspace_accounts();
    let (fake_a, driver_a) = setup_member_sync_bot_group_driver();
    let mut caps = fake_a.hello().await.unwrap().capabilities;
    caps.directory = CapabilityState::available(DirectorySpec {
        supports_self_context: true,
        supports_people_lookup: false,
        supports_department_list: false,
        supports_department_members: false,
        supports_search: false,
        provides_reporting_line: false,
        provides_work_location: false,
        max_page_limit: 50,
    });
    fake_a.set_capabilities(caps);
    let (_fake_b, driver_b) = setup_member_sync_bot_group_driver();

    let (conn_sess, _) = h
        .create_registered_conn(ext_ws::BOT_ADAPTER, driver_a.clone())
        .await;
    h.channels.drivers().unregister(&conn_sess);
    steve_store::testkit::channels::set_connection_caps(
        h.env.store(),
        &conn_sess,
        &["msg.receive", "msg.send"],
    )
    .expect("disable directory.read cap");

    // Sub-case A: single-session abort while suspended in `configure_capabilities`.
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    driver_a.set_configure_caps_barrier(entered.clone(), release.clone());

    let cancel_a = tokio_util::sync::CancellationToken::new();
    let sess_a = tokio::spawn(v2_session::run_v2_session(
        h.channels.clone(),
        WS.to_owned(),
        conn_sess.clone(),
        driver_a.clone(),
        v2_test_session_cfg(),
        cancel_a,
    ));
    tokio::time::timeout(EVENTUALLY, entered.notified())
        .await
        .expect("entered configure_capabilities");

    let pending = h
        .channels
        .drivers()
        .get(&conn_sess)
        .expect("driver registered during configure_capabilities");
    assert!(
        !pending.effective_hello().capabilities.directory.is_usable(),
        "capability allowlist must be applied before registering BoundDriver"
    );

    sess_a.abort();
    assert!(sess_a.await.unwrap_err().is_cancelled());
    assert!(
        h.channels.drivers().get(&conn_sess).is_none(),
        "abort during configure_capabilities must roll back BoundDriver instead of leaking it"
    );

    // Sub-case B: replacement registered while `sess_a2` is parked in `configure_capabilities`.
    let entered2 = Arc::new(tokio::sync::Notify::new());
    let release2 = Arc::new(tokio::sync::Notify::new());
    driver_a.set_configure_caps_barrier(entered2.clone(), release2.clone());

    let cancel_a2 = tokio_util::sync::CancellationToken::new();
    let sess_a2 = tokio::spawn(v2_session::run_v2_session(
        h.channels.clone(),
        WS.to_owned(),
        conn_sess.clone(),
        driver_a.clone(),
        v2_test_session_cfg(),
        cancel_a2,
    ));
    tokio::time::timeout(EVENTUALLY, entered2.notified())
        .await
        .expect("entered configure_capabilities for sess_a2");

    let bound_b2 = v2_session::register_v2_driver(
        &h.channels,
        WS,
        &conn_sess,
        driver_b.clone(),
        V2_CALL_TIMEOUT,
    )
    .await
    .unwrap();

    sess_a2.abort();
    assert!(sess_a2.await.unwrap_err().is_cancelled());
    assert!(
        h.channels
            .drivers()
            .get(&conn_sess)
            .is_some_and(|cur| Arc::ptr_eq(&cur, &bound_b2)),
        "RegisterRollbackGuard must use unregister_if and preserve newer replacement driver"
    );
    assert!(
        h.channels
            .drivers()
            .unregister_if(&conn_sess, &bound_b2)
            .is_some()
    );
}

/// N5 regression: cover remaining S2 register/drop permutations together with `live_turns` state:
/// Order 1 (`A_reg -> A_drop -> B_reg -> B_drop`), Order 3 (`A_reg -> B_reg -> B_drop -> A_drop`),
/// and a 3-session chain (`A_reg -> B_reg -> B_drop -> C_reg -> A_drop -> C_drop`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn n5_session_exit_order_matrix_and_live_turns() {
    use steve_channels::live_turn::PendingDecisionKind;

    let h = Harness::new();
    h.seed_owner_and_peer_workspace_accounts();
    let now = h.channels.now();
    let (_fake_seed, driver_seed) = setup_member_sync_bot_group_driver();

    let (conn_bot, _) = h
        .create_registered_conn(ext_ws::BOT_ADAPTER, driver_seed)
        .await;
    h.channels.drivers().unregister(&conn_bot);

    // Order 1: normal sequential graceful exit (`A_reg -> A_drop -> B_reg -> B_drop`).
    let (fake_a1, driver_a1) = setup_member_sync_bot_group_driver();
    let cancel_a1 = tokio_util::sync::CancellationToken::new();
    let sess_a1 = tokio::spawn(v2_session::run_v2_session(
        h.channels.clone(),
        WS.to_owned(),
        conn_bot.clone(),
        driver_a1,
        v2_test_session_cfg(),
        cancel_a1.clone(),
    ));
    eventually("order1 sess_a1 ready", || async {
        h.channels.drivers().get(&conn_bot).is_some() && fake_a1.subscriber_count() > 0
    })
    .await;
    let bound_a1 = h.channels.drivers().get(&conn_bot).unwrap();
    let (turn_a1, apr_a1, inp_a1, tok_a1) =
        seed_active_live_turn_and_prompts(&h.channels, &bound_a1, &conn_bot, "n5_o1_a", now).await;
    cancel_a1.cancel();
    sess_a1.await.unwrap().unwrap();
    assert!(h.channels.drivers().get(&conn_bot).is_none());
    assert!(!h.channels.live_turns().active_turn_ids().contains(&turn_a1));
    assert!(tok_a1.is_cancelled());
    assert!(!h.channels.live_turns().has_pending_decision(&apr_a1));
    assert!(!h.channels.live_turns().has_pending_decision(&inp_a1));

    let (fake_b1, driver_b1) = setup_member_sync_bot_group_driver();
    let cancel_b1 = tokio_util::sync::CancellationToken::new();
    let sess_b1 = tokio::spawn(v2_session::run_v2_session(
        h.channels.clone(),
        WS.to_owned(),
        conn_bot.clone(),
        driver_b1,
        v2_test_session_cfg(),
        cancel_b1.clone(),
    ));
    eventually("order1 sess_b1 ready", || async {
        h.channels.drivers().get(&conn_bot).is_some() && fake_b1.subscriber_count() > 0
    })
    .await;
    let bound_b1 = h.channels.drivers().get(&conn_bot).unwrap();
    let (turn_b1, apr_b1, inp_b1, tok_b1) =
        seed_active_live_turn_and_prompts(&h.channels, &bound_b1, &conn_bot, "n5_o1_b", now).await;
    cancel_b1.cancel();
    sess_b1.await.unwrap().unwrap();
    assert!(h.channels.drivers().get(&conn_bot).is_none());
    assert!(!h.channels.live_turns().active_turn_ids().contains(&turn_b1));
    assert!(tok_b1.is_cancelled());
    assert!(!h.channels.live_turns().has_pending_decision(&apr_b1));
    assert!(!h.channels.live_turns().has_pending_decision(&inp_b1));

    // Order 3: overlap, replacement exits first (`A_reg -> B_reg -> B_drop -> A_drop`).
    let (fake_a3, driver_a3) = setup_member_sync_bot_group_driver();
    let cancel_a3 = tokio_util::sync::CancellationToken::new();
    let sess_a3 = tokio::spawn(v2_session::run_v2_session(
        h.channels.clone(),
        WS.to_owned(),
        conn_bot.clone(),
        driver_a3,
        v2_test_session_cfg(),
        cancel_a3,
    ));
    eventually("order3 sess_a3 ready", || async {
        h.channels.drivers().get(&conn_bot).is_some() && fake_a3.subscriber_count() > 0
    })
    .await;
    let bound_a3 = h.channels.drivers().get(&conn_bot).unwrap();

    let (fake_b3, driver_b3) = setup_member_sync_bot_group_driver();
    let cancel_b3 = tokio_util::sync::CancellationToken::new();
    let sess_b3 = tokio::spawn(v2_session::run_v2_session(
        h.channels.clone(),
        WS.to_owned(),
        conn_bot.clone(),
        driver_b3,
        v2_test_session_cfg(),
        cancel_b3.clone(),
    ));
    eventually("order3 sess_b3 ready", || async {
        h.channels
            .drivers()
            .get(&conn_bot)
            .is_some_and(|cur| !Arc::ptr_eq(&cur, &bound_a3))
            && fake_b3.subscriber_count() > 0
    })
    .await;
    let bound_b3 = h.channels.drivers().get(&conn_bot).unwrap();
    let (turn_b3, apr_b3, inp_b3, tok_b3) =
        seed_active_live_turn_and_prompts(&h.channels, &bound_b3, &conn_bot, "n5_o3_b", now).await;

    cancel_b3.cancel();
    sess_b3.await.unwrap().unwrap();
    assert!(h.channels.drivers().get(&conn_bot).is_none());
    assert!(!h.channels.live_turns().active_turn_ids().contains(&turn_b3));
    assert!(tok_b3.is_cancelled());
    assert!(!h.channels.live_turns().has_pending_decision(&apr_b3));
    assert!(!h.channels.live_turns().has_pending_decision(&inp_b3));

    sess_a3.abort();
    assert!(sess_a3.await.unwrap_err().is_cancelled());
    assert!(h.channels.drivers().get(&conn_bot).is_none());

    // 3-session chain (`A_reg -> B_reg -> B_drop -> C_reg -> A_drop -> C_drop`).
    let (fake_a_chain, driver_a_chain) = setup_member_sync_bot_group_driver();
    let cancel_a_chain = tokio_util::sync::CancellationToken::new();
    let sess_a_chain = tokio::spawn(v2_session::run_v2_session(
        h.channels.clone(),
        WS.to_owned(),
        conn_bot.clone(),
        driver_a_chain,
        v2_test_session_cfg(),
        cancel_a_chain,
    ));
    eventually("chain sess_a ready", || async {
        h.channels.drivers().get(&conn_bot).is_some() && fake_a_chain.subscriber_count() > 0
    })
    .await;
    let bound_a_chain = h.channels.drivers().get(&conn_bot).unwrap();

    let (fake_b_chain, driver_b_chain) = setup_member_sync_bot_group_driver();
    let cancel_b_chain = tokio_util::sync::CancellationToken::new();
    let sess_b_chain = tokio::spawn(v2_session::run_v2_session(
        h.channels.clone(),
        WS.to_owned(),
        conn_bot.clone(),
        driver_b_chain,
        v2_test_session_cfg(),
        cancel_b_chain.clone(),
    ));
    eventually("chain sess_b ready", || async {
        h.channels
            .drivers()
            .get(&conn_bot)
            .is_some_and(|cur| !Arc::ptr_eq(&cur, &bound_a_chain))
            && fake_b_chain.subscriber_count() > 0
    })
    .await;
    cancel_b_chain.cancel();
    sess_b_chain.await.unwrap().unwrap();
    assert!(h.channels.drivers().get(&conn_bot).is_none());

    let (fake_c_chain, driver_c_chain) = setup_member_sync_bot_group_driver();
    let cancel_c_chain = tokio_util::sync::CancellationToken::new();
    let sess_c_chain = tokio::spawn(v2_session::run_v2_session(
        h.channels.clone(),
        WS.to_owned(),
        conn_bot.clone(),
        driver_c_chain,
        v2_test_session_cfg(),
        cancel_c_chain.clone(),
    ));
    eventually("chain sess_c ready", || async {
        h.channels.drivers().get(&conn_bot).is_some() && fake_c_chain.subscriber_count() > 0
    })
    .await;
    let bound_c_chain = h.channels.drivers().get(&conn_bot).unwrap();
    let (turn_c, apr_c, inp_c, tok_c) =
        seed_active_live_turn_and_prompts(&h.channels, &bound_c_chain, &conn_bot, "n5_o3_c", now)
            .await;

    // Delayed unwind of A must preserve C's driver and live turns.
    sess_a_chain.abort();
    assert!(sess_a_chain.await.unwrap_err().is_cancelled());
    assert!(
        h.channels
            .drivers()
            .get(&conn_bot)
            .is_some_and(|cur| Arc::ptr_eq(&cur, &bound_c_chain))
    );
    assert!(h.channels.live_turns().active_turn_ids().contains(&turn_c));
    assert!(!tok_c.is_cancelled());
    assert_eq!(
        h.channels.live_turns().pending_decision_target(&apr_c),
        Some((PendingDecisionKind::Approval, conn_bot.clone()))
    );
    assert_eq!(
        h.channels.live_turns().pending_decision_target(&inp_c),
        Some((PendingDecisionKind::HumanInput, conn_bot.clone()))
    );

    cancel_c_chain.cancel();
    sess_c_chain.await.unwrap().unwrap();
    assert!(h.channels.drivers().get(&conn_bot).is_none());
    assert!(!h.channels.live_turns().active_turn_ids().contains(&turn_c));
    assert!(tok_c.is_cancelled());
    assert!(!h.channels.live_turns().has_pending_decision(&apr_c));
    assert!(!h.channels.live_turns().has_pending_decision(&inp_c));
}
