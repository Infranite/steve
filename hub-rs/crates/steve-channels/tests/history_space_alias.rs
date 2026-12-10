//! Integration tests for platform-neutral canonical space alias resolution and fail-closed
//! unexpected-space dropping during `channel.v2` history backfill.

#[path = "support/digest_env.rs"]
mod digest_env;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use digest_env::TestEnv;
use steve_channel_api::{
    AckBatchReq, ActorOrigin, ChannelCapabilities, ChannelDriver, ChannelError, ChannelErrorCode,
    ChannelHello, CloseTurnReq, ConfigureCapabilitiesReq, DeleteMessageReq, DepartmentListPage,
    DepartmentListReq, DepartmentMembersReq, DirectoryLookupReq, DirectoryLookupRes,
    DirectorySearchReq, DirectorySelfContext, DisconnectReq, DisconnectRes, DriverHealth,
    EditMessageReq, EditReceipt, ErrorScope, ExpandForwardReq, ExternalBoundary, ForwardedBundle,
    GetMessagesReq, HistoryOrder, HistoryPage, HistoryReq, InboundBatch, InteractionAck,
    InteractionId, MarkReadReq, MediaDownloadReq, MediaPayload, MediaUploadReq, MediaUploadRes,
    MemberListPage, MemberListReq, MessageContent, MessageCreatedEvent, MessageLocator,
    MessageReceipt, OpenDirectSpaceReq, OpenTurnReq, OrgPersonPage, PlatformMessageId,
    PrincipalRef, ProactiveNotifyReq, ProfileCallReq, ProfileCallRes, ProfileLookupReq,
    ProfileLookupRes, PromptApprovalReq, PromptHumanInputReq, ReactionReceipt, ReactionReq,
    RemoteSpaceId, RetryDirective, SearchReq, SendMessageReq, SettleApprovalReq,
    SettleHumanInputReq, SpaceKind as V2SpaceKind, SpaceListPage, SpaceListReq, SpaceMetadata,
    SubscribeReq, SubscribeRes, ThreadHistoryReq, TimestampMs, TurnEventReq, TurnHandle,
    TurnReceipt, TypingReq,
};
use steve_channels::conversations::Thread;
use steve_channels::fake::channel::FakeChannel;
use steve_channels::fake::v2::{CapabilityProfile, DEFAULT_PEER_ID, FakeChannelDriver};
use steve_channels::history_sync::{SpaceBackfillStatus, backfill_single_space};
use steve_channels::{Channels, messages, v2_session};
use steve_flow::testkit::FakeCore;
use steve_flow::{FlowSetup, LinearExecutor};
use steve_modules::Clock;
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::testkit::{ME, WS, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_store::Store;
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct NoopThread;

impl Thread for NoopThread {
    fn say(
        &self,
        _ws: &str,
        _turn: steve_channels::conversations::Turn,
    ) -> Result<steve_channels::conversations::SayReceipt, String> {
        Ok(steve_channels::conversations::SayReceipt::accepted(
            "m_unused",
        ))
    }
}

struct AliasTestDriver {
    inner: Arc<FakeChannelDriver>,
    history: Mutex<HashMap<String, Vec<MessageCreatedEvent>>>,
    space_meta: Mutex<HashMap<String, Result<SpaceMetadata, ChannelError>>>,
    get_space_calls: Mutex<Vec<String>>,
    get_space_completed: Mutex<Vec<String>>,
    get_space_delay: Mutex<Option<Duration>>,
}

impl AliasTestDriver {
    fn new() -> Self {
        Self {
            inner: Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot)),
            history: Mutex::new(HashMap::new()),
            space_meta: Mutex::new(HashMap::new()),
            get_space_calls: Mutex::new(Vec::new()),
            get_space_completed: Mutex::new(Vec::new()),
            get_space_delay: Mutex::new(None),
        }
    }

    fn set_history(&self, space_ext: &str, msgs: Vec<MessageCreatedEvent>) {
        self.history
            .lock()
            .unwrap()
            .insert(space_ext.to_owned(), msgs);
    }

    fn set_space_meta(&self, requested_ext: &str, res: Result<SpaceMetadata, ChannelError>) {
        self.space_meta
            .lock()
            .unwrap()
            .insert(requested_ext.to_owned(), res);
    }

    fn set_get_space_delay(&self, delay: Option<Duration>) {
        *self.get_space_delay.lock().unwrap() = delay;
    }

    fn get_space_calls(&self) -> Vec<String> {
        self.get_space_calls.lock().unwrap().clone()
    }

    fn completed_get_space_calls(&self) -> Vec<String> {
        self.get_space_completed.lock().unwrap().clone()
    }
}

#[async_trait]
impl ChannelDriver for AliasTestDriver {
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
    ) -> Result<(SubscribeRes, mpsc::Receiver<InboundBatch>), ChannelError> {
        self.inner.subscribe(req).await
    }
    async fn ack(&self, req: AckBatchReq) -> Result<(), ChannelError> {
        self.inner.ack(req).await
    }
    async fn get_space(&self, space_id: &RemoteSpaceId) -> Result<SpaceMetadata, ChannelError> {
        self.get_space_calls
            .lock()
            .unwrap()
            .push(space_id.as_str().to_owned());
        let delay = *self.get_space_delay.lock().unwrap();
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
        let custom = self
            .space_meta
            .lock()
            .unwrap()
            .get(space_id.as_str())
            .cloned();
        let res = match custom {
            Some(res) => res,
            None => self.inner.get_space(space_id).await,
        };
        self.get_space_completed
            .lock()
            .unwrap()
            .push(space_id.as_str().to_owned());
        res
    }
    async fn list_spaces(&self, req: SpaceListReq) -> Result<SpaceListPage, ChannelError> {
        self.inner.list_spaces(req).await
    }
    async fn list_members(&self, req: MemberListReq) -> Result<MemberListPage, ChannelError> {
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
        if let Some(msgs) = self
            .history
            .lock()
            .unwrap()
            .get(req.space_id.as_str())
            .cloned()
        {
            return Ok(HistoryPage {
                messages: msgs,
                next_page_token: None,
                complete: true,
            });
        }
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
        id: &InteractionId,
        ack: InteractionAck,
    ) -> Result<(), ChannelError> {
        self.inner.ack_interaction(id, ack).await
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

struct Harness {
    env: TestEnv,
    _keys: TempDir,
    ch: Channels,
    con: String,
}

fn setup() -> Harness {
    let core = Arc::new(FakeCore::default());
    let flow_setup = FlowSetup::new(core);
    let env = TestEnv::new(|r| {
        flow_setup.register(r);
        connections::register(r);
    });
    let keys = tempfile::tempdir().expect("tmp");
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).expect("keys")),
    );
    let fake = Arc::new(FakeChannel::new());
    let conns = Connections::builder(
        env.modules.clone(),
        vault,
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .provider(fake.clone())
    .build();
    let flow = flow_setup
        .connections(conns.clone())
        .build(env.modules.clone(), Arc::new(LinearExecutor));
    let ch = Channels::builder(env.modules.clone(), conns, Arc::new(flow))
        .adapter(fake)
        .thread(Arc::new(NoopThread))
        .build();
    let (con, _) =
        FakeChannel::seed_connection(env.store(), &caller(WS, ME), None).expect("connection");
    Harness {
        env,
        _keys: keys,
        ch,
        con,
    }
}

fn seed_space_without_avatar(store: &Store, con: &str, space_id: &str, ext_id: &str, name: &str) {
    steve_store::testkit::channels::seed_space_with_identity(
        store,
        space_id,
        WS,
        FakeChannel::SYSTEM,
        Some(con),
        "group",
        ext_id,
        name,
        4,
        None,
        None,
        Some(con),
        None,
    )
    .expect("seed space");
}

/// Seeds a named group with a valid `avatar_asset_id` so alias-resolution assertions are isolated
/// from background group-avatar backfill `get_space` RPCs (covered separately below).
fn seed_space(store: &Store, con: &str, space_id: &str, ext_id: &str, name: &str) {
    seed_space_without_avatar(store, con, space_id, ext_id, name);
    let asset = format!("a.c.{space_id}.v1");
    let updated = store
        .write(|w| {
            steve_store::channel_spaces::v2::update_presentation_meta(
                w,
                WS,
                space_id,
                Some(&asset),
                None,
                steve_types::SpaceEventKind::Config,
                1,
            )
        })
        .expect("seed space avatar");
    assert!(
        updated,
        "expected seeded space {space_id} to update presentation meta"
    );
}

fn sample_meta(space_id: &str, name: &str, shared_key: Option<&str>) -> SpaceMetadata {
    SpaceMetadata {
        space_id: RemoteSpaceId::from(space_id),
        kind: V2SpaceKind::Group,
        name: name.to_owned(),
        topic: None,
        avatar_url: None,
        avatar_asset_id: None,
        member_count: Some(4),
        human_member_count: Some(3),
        bot_member_count: Some(1),
        external_boundary: ExternalBoundary::InternalOnly,
        shared_space_key: shared_key.map(str::to_owned),
        archived: false,
        native_url: None,
    }
}

fn sample_msg(space_ext: &str, msg_ext: &str, text: &str, at_ms: i64) -> MessageCreatedEvent {
    MessageCreatedEvent {
        locator: MessageLocator {
            space_id: RemoteSpaceId::from(space_ext),
            source_id: None,
            platform_id: Some(PlatformMessageId::from(msg_ext)),
        },
        thread_id: None,
        root_locator: None,
        reply_to: None,
        sender: PrincipalRef::human(DEFAULT_PEER_ID, "Peer"),
        actor_origin: ActorOrigin::Peer,
        content: MessageContent::plain(text),
        created_at: TimestampMs::new(at_ms),
        edited_at: None,
        mentions_self: false,
        is_backfill: false,
        reactions: Vec::new(),
        deleted: None,
    }
}

fn messages_in_space(store: &Store, space_id: &str) -> Vec<messages::ChanMessage> {
    messages::page_before(store, space_id, ME, None, 100).unwrap()
}

const BG_GET_SPACE_POLL_TIMEOUT: Duration = Duration::from_secs(2);
const BG_GET_SPACE_POLL_INTERVAL: Duration = Duration::from_millis(10);
const BG_GET_SPACE_QUIET_WINDOW: Duration = Duration::from_millis(100);

async fn wait_for_completed_get_space(drv: &AliasTestDriver, space_ext: &str, expected: usize) {
    let deadline = tokio::time::Instant::now() + BG_GET_SPACE_POLL_TIMEOUT;
    loop {
        let completed = drv.completed_get_space_calls();
        let count = completed.iter().filter(|s| s.as_str() == space_ext).count();
        if count >= expected {
            assert_eq!(
                count,
                expected,
                "expected {expected} completed get_space calls for {space_ext}, got {count} (all calls={:?}, completed={completed:?})",
                drv.get_space_calls()
            );
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out after {:?} waiting for {expected} completed get_space calls for {space_ext} (got {count}, all calls={:?}, completed={completed:?})",
            BG_GET_SPACE_POLL_TIMEOUT,
            drv.get_space_calls()
        );
        tokio::time::sleep(BG_GET_SPACE_POLL_INTERVAL).await;
    }
}

async fn wait_for_member_sync_idle(ch: &steve_channels::Channels, conn: &str, space_ext: &str) {
    let deadline = tokio::time::Instant::now() + BG_GET_SPACE_POLL_TIMEOUT;
    loop {
        if !steve_channels::inbound_v2::member_sync_is_inflight(ch, conn, space_ext) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out after {:?} waiting for member sync idle on {space_ext}",
            BG_GET_SPACE_POLL_TIMEOUT
        );
        tokio::time::sleep(BG_GET_SPACE_POLL_INTERVAL).await;
    }
}

async fn assert_get_space_stays<F>(drv: &AliasTestDriver, label: &str, mut predicate: F)
where
    F: FnMut(&[String]) -> bool,
{
    let deadline = tokio::time::Instant::now() + BG_GET_SPACE_QUIET_WINDOW;
    loop {
        let calls = drv.get_space_calls();
        assert!(predicate(&calls), "{label}: calls={calls:?}");
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(BG_GET_SPACE_POLL_INTERVAL).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn history_sync_resolves_canonical_space_aliases_and_fails_closed_otherwise() {
    let h = setup();
    let base_ms = h.env.clock.now() - 600_000;
    let drv = Arc::new(AliasTestDriver::new());

    // 1) Matching locator (`ext_direct_1`): 0 `get_space` RPCs, `alias_resolved == 0`.
    seed_space(
        h.env.store(),
        &h.con,
        "spc_direct_1",
        "ext_direct_1",
        "Direct Group",
    );
    drv.set_history(
        "ext_direct_1",
        vec![
            sample_msg("ext_direct_1", "m_dir_1", "direct-1", base_ms + 1_000),
            sample_msg("ext_direct_1", "m_dir_2", "direct-2", base_ms + 2_000),
        ],
    );

    // 2) Legacy alias (`ext_legacy_1`) -> driver `get_space` resolves canonical `meta.space_id` (`ext_canon_1`),
    //    messages arrive labeled with `ext_canon_1`, including one already ingested on the canonical row.
    seed_space(h.env.store(), &h.con, "spc_legacy_1", "ext_legacy_1", "");
    seed_space(
        h.env.store(),
        &h.con,
        "spc_canon_1",
        "ext_canon_1",
        "Canonical Group",
    );
    drv.set_space_meta(
        "ext_legacy_1",
        Ok(sample_meta(
            "ext_canon_1",
            "Canonical Group",
            Some("ext_canon_1"),
        )),
    );
    drv.set_space_meta(
        "ext_canon_1",
        Ok(sample_meta(
            "ext_canon_1",
            "Canonical Group",
            Some("ext_canon_1"),
        )),
    );
    drv.set_history(
        "ext_legacy_1",
        vec![
            sample_msg(
                "ext_canon_1",
                "m_alias_dup",
                "already-in-canon",
                base_ms + 3_000,
            ),
            sample_msg(
                "ext_canon_1",
                "m_alias_new_1",
                "new-alias-1",
                base_ms + 4_000,
            ),
            sample_msg(
                "ext_canon_1",
                "m_alias_new_2",
                "new-alias-2",
                base_ms + 5_000,
            ),
        ],
    );

    // 3) Alias via `meta.shared_space_key` (`ext_legacy_shared` -> `ext_shared_key`), when `meta.space_id` differs.
    seed_space(
        h.env.store(),
        &h.con,
        "spc_legacy_shared",
        "ext_legacy_shared",
        "",
    );
    seed_space(
        h.env.store(),
        &h.con,
        "spc_shared_target",
        "ext_shared_key",
        "Shared Group",
    );
    drv.set_space_meta(
        "ext_legacy_shared",
        Ok(sample_meta(
            "ext_primary_alias",
            "Shared Group",
            Some("ext_shared_key"),
        )),
    );
    drv.set_history(
        "ext_legacy_shared",
        vec![
            sample_msg("ext_shared_key", "m_shared_1", "shared-1", base_ms + 6_000),
            sample_msg("ext_shared_key", "m_shared_2", "shared-2", base_ms + 7_000),
        ],
    );

    // 4) Genuinely unexpected space: requested `ext_wrong_req` gets messages labeled `ext_other_space`,
    //    while `get_space("ext_wrong_req")` reports `ext_wrong_req` (unrelated to `ext_other_space`).
    seed_space(
        h.env.store(),
        &h.con,
        "spc_wrong_req",
        "ext_wrong_req",
        "Wrong Source",
    );
    seed_space(
        h.env.store(),
        &h.con,
        "spc_other",
        "ext_other_space",
        "Other Group",
    );
    drv.set_space_meta(
        "ext_wrong_req",
        Ok(sample_meta("ext_wrong_req", "Wrong Source", None)),
    );
    drv.set_history(
        "ext_wrong_req",
        vec![
            sample_msg(
                "ext_other_space",
                "m_bad_1",
                "unexpected-1",
                base_ms + 8_000,
            ),
            sample_msg(
                "ext_other_space",
                "m_bad_2",
                "unexpected-2",
                base_ms + 9_000,
            ),
        ],
    );

    // 5) `get_space` transient error, timeout, and `CapabilityUnsupported` -> fail closed.
    seed_space(h.env.store(), &h.con, "spc_err", "ext_err_req", "Err Group");
    drv.set_space_meta(
        "ext_err_req",
        Err(ChannelError::simple(
            ChannelErrorCode::NetworkTimeout,
            RetryDirective::Backoff,
            ErrorScope::TargetSpace,
        )),
    );
    drv.set_history(
        "ext_err_req",
        vec![
            sample_msg("ext_canon_err", "m_err_1", "err-1", base_ms + 10_000),
            sample_msg("ext_canon_err", "m_err_2", "err-2", base_ms + 11_000),
        ],
    );

    seed_space(
        h.env.store(),
        &h.con,
        "spc_timeout",
        "ext_timeout_req",
        "Timeout Group",
    );
    drv.set_space_meta(
        "ext_timeout_req",
        Ok(sample_meta("ext_canon_timeout", "Timeout Group", None)),
    );
    drv.set_history(
        "ext_timeout_req",
        vec![
            sample_msg("ext_canon_timeout", "m_to_1", "timeout-1", base_ms + 12_000),
            sample_msg("ext_canon_timeout", "m_to_2", "timeout-2", base_ms + 13_000),
        ],
    );

    seed_space(
        h.env.store(),
        &h.con,
        "spc_unsup",
        "ext_unsup_req",
        "Unsup Group",
    );
    drv.set_space_meta(
        "ext_unsup_req",
        Err(ChannelError::simple(
            ChannelErrorCode::CapabilityUnsupported,
            RetryDirective::Never,
            ErrorScope::TargetSpace,
        )),
    );
    drv.set_history(
        "ext_unsup_req",
        vec![sample_msg(
            "ext_canon_unsup",
            "m_un_1",
            "unsup-1",
            base_ms + 14_000,
        )],
    );

    seed_space(
        h.env.store(),
        &h.con,
        "spc_circuit",
        "ext_circuit_req",
        "Circuit Group",
    );
    drv.set_history(
        "ext_circuit_req",
        vec![sample_msg(
            "ext_canon_circuit",
            "m_cc_1",
            "circuit-1",
            base_ms + 15_000,
        )],
    );

    let bound =
        v2_session::register_v2_driver(&h.ch, WS, &h.con, drv.clone(), Duration::from_secs(2))
            .await
            .expect("register driver");

    // Seed one live copy of `m_alias_dup` directly into the canonical space first.
    let live_env = steve_channel_api::InboundEnvelope {
        event_id: steve_channel_api::EventId::new("evt_live_dup"),
        cursor: None,
        occurred_at: TimestampMs::new(base_ms + 3_000),
        time_precision_ms: 1000,
        received_at: TimestampMs::new(h.env.clock.now()),
        payload: steve_channel_api::InboundEvent::MessageCreated(sample_msg(
            "ext_canon_1",
            "m_alias_dup",
            "already-in-canon",
            base_ms + 3_000,
        )),
    };
    steve_channels::inbound_v2::handle_envelope_with_timeout(
        &h.ch,
        WS,
        &bound,
        live_env,
        Duration::from_secs(2),
    )
    .await
    .expect("seed canonical live msg");
    wait_for_completed_get_space(&drv, "ext_canon_1", 1).await;
    wait_for_member_sync_idle(&h.ch, &h.con, "ext_canon_1").await;
    let calls_before = drv.get_space_calls().len();

    let cancel = CancellationToken::new();

    // Case 1: exact space match -> 0 `get_space` calls from alias resolution (when avatar is present).
    let direct = backfill_single_space(
        &h.ch,
        WS,
        &h.con,
        &bound,
        &RemoteSpaceId::from("ext_direct_1"),
        base_ms,
        base_ms + 100_000,
        HistoryOrder::Asc,
        50,
        2,
        Duration::from_secs(2),
        &cancel,
        "cursor_reset",
    )
    .await;
    assert_eq!(direct.status, SpaceBackfillStatus::Ok);
    assert_eq!(direct.recovered, 2);
    assert_eq!(direct.alias_resolved, 0);
    assert_eq!(direct.dropped_unexpected_space, 0);
    assert_get_space_stays(
        &drv,
        "exact-match backfill must not trigger get_space when avatar is already present",
        |calls| calls.len() == calls_before && !calls.iter().any(|s| s == "ext_direct_1"),
    )
    .await;

    // Case 2: legacy numeric/alternate id resolved via `meta.space_id` (`get_space` called once).
    let alias_res = backfill_single_space(
        &h.ch,
        WS,
        &h.con,
        &bound,
        &RemoteSpaceId::from("ext_legacy_1"),
        base_ms,
        base_ms + 100_000,
        HistoryOrder::Asc,
        50,
        2,
        Duration::from_secs(2),
        &cancel,
        "cursor_reset",
    )
    .await;
    assert_eq!(alias_res.status, SpaceBackfillStatus::Ok);
    assert_eq!(alias_res.recovered, 2);
    assert_eq!(alias_res.duplicates, 1);
    assert_eq!(alias_res.alias_resolved, 3);
    assert_eq!(alias_res.dropped_unexpected_space, 0);
    assert_eq!(
        drv.get_space_calls()
            .iter()
            .filter(|s| s.as_str() == "ext_legacy_1")
            .count(),
        1,
        "alias lookup must issue at most 1 get_space RPC across multi-message page"
    );
    assert_eq!(messages_in_space(h.env.store(), "spc_canon_1").len(), 3);
    assert!(messages_in_space(h.env.store(), "spc_legacy_1").is_empty());

    // Case 3: canonical alias via `meta.shared_space_key`.
    let shared_res = backfill_single_space(
        &h.ch,
        WS,
        &h.con,
        &bound,
        &RemoteSpaceId::from("ext_legacy_shared"),
        base_ms,
        base_ms + 100_000,
        HistoryOrder::Asc,
        50,
        2,
        Duration::from_secs(2),
        &cancel,
        "stream_gap",
    )
    .await;
    assert_eq!(shared_res.status, SpaceBackfillStatus::Ok);
    assert_eq!(shared_res.recovered, 2);
    assert_eq!(shared_res.alias_resolved, 2);
    assert_eq!(shared_res.dropped_unexpected_space, 0);
    assert_eq!(
        drv.get_space_calls()
            .iter()
            .filter(|s| s.as_str() == "ext_legacy_shared")
            .count(),
        1
    );
    assert_eq!(
        messages_in_space(h.env.store(), "spc_shared_target").len(),
        2
    );

    // Case 4: genuinely different space must still be dropped and counted.
    let wrong_res = backfill_single_space(
        &h.ch,
        WS,
        &h.con,
        &bound,
        &RemoteSpaceId::from("ext_wrong_req"),
        base_ms,
        base_ms + 100_000,
        HistoryOrder::Asc,
        50,
        2,
        Duration::from_secs(2),
        &cancel,
        "cursor_reset",
    )
    .await;
    assert_eq!(wrong_res.status, SpaceBackfillStatus::Ok);
    assert_eq!(wrong_res.recovered, 0);
    assert_eq!(wrong_res.alias_resolved, 0);
    assert_eq!(wrong_res.dropped_unexpected_space, 2);
    assert!(messages_in_space(h.env.store(), "spc_other").is_empty());
    assert_eq!(
        drv.get_space_calls()
            .iter()
            .filter(|s| s.as_str() == "ext_wrong_req")
            .count(),
        1
    );

    // Case 5a: `get_space` error fails closed and calls `get_space` once across 2 messages.
    let err_res = backfill_single_space(
        &h.ch,
        WS,
        &h.con,
        &bound,
        &RemoteSpaceId::from("ext_err_req"),
        base_ms,
        base_ms + 100_000,
        HistoryOrder::Asc,
        50,
        2,
        Duration::from_secs(2),
        &cancel,
        "stream_gap",
    )
    .await;
    assert_eq!(err_res.recovered, 0);
    assert_eq!(err_res.alias_resolved, 0);
    assert_eq!(err_res.dropped_unexpected_space, 2);
    assert_eq!(
        drv.get_space_calls()
            .iter()
            .filter(|s| s.as_str() == "ext_err_req")
            .count(),
        1
    );

    // Case 5b: `get_space` timeout fails closed and calls `get_space` once.
    drv.set_get_space_delay(Some(Duration::from_millis(250)));
    let to_res = backfill_single_space(
        &h.ch,
        WS,
        &h.con,
        &bound,
        &RemoteSpaceId::from("ext_timeout_req"),
        base_ms,
        base_ms + 100_000,
        HistoryOrder::Asc,
        50,
        2,
        Duration::from_millis(60),
        &cancel,
        "stream_gap",
    )
    .await;
    drv.set_get_space_delay(None);
    assert_eq!(to_res.recovered, 0);
    assert_eq!(to_res.alias_resolved, 0);
    assert_eq!(to_res.dropped_unexpected_space, 2);
    assert_eq!(
        drv.get_space_calls()
            .iter()
            .filter(|s| s.as_str() == "ext_timeout_req")
            .count(),
        1
    );

    // Case 5c: `CapabilityUnsupported` fails closed and opens the session circuit breaker so
    // subsequent mismatched spaces fail closed with 0 extra `get_space` RPCs.
    let unsup_res = backfill_single_space(
        &h.ch,
        WS,
        &h.con,
        &bound,
        &RemoteSpaceId::from("ext_unsup_req"),
        base_ms,
        base_ms + 100_000,
        HistoryOrder::Asc,
        50,
        2,
        Duration::from_secs(2),
        &cancel,
        "stream_gap",
    )
    .await;
    assert_eq!(unsup_res.recovered, 0);
    assert_eq!(unsup_res.dropped_unexpected_space, 1);

    let circuit_res = backfill_single_space(
        &h.ch,
        WS,
        &h.con,
        &bound,
        &RemoteSpaceId::from("ext_circuit_req"),
        base_ms,
        base_ms + 100_000,
        HistoryOrder::Asc,
        50,
        2,
        Duration::from_secs(2),
        &cancel,
        "stream_gap",
    )
    .await;
    assert_eq!(circuit_res.recovered, 0);
    assert_eq!(circuit_res.dropped_unexpected_space, 1);
    assert!(
        !drv.get_space_calls()
            .iter()
            .any(|s| s.as_str() == "ext_circuit_req"),
        "unsupported circuit breaker should skip additional get_space RPCs"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn history_sync_exact_match_missing_avatar_backfill_is_bounded_and_cooled_down() {
    let h = setup();
    let base_ms = h.env.clock.now() - 600_000;
    let drv = Arc::new(AliasTestDriver::new());

    seed_space_without_avatar(
        h.env.store(),
        &h.con,
        "spc_direct_no_avatar",
        "ext_direct_no_avatar",
        "No Avatar Group",
    );
    drv.set_space_meta(
        "ext_direct_no_avatar",
        Ok(sample_meta("ext_direct_no_avatar", "No Avatar Group", None)),
    );
    drv.set_history(
        "ext_direct_no_avatar",
        vec![
            sample_msg(
                "ext_direct_no_avatar",
                "m_dna_1",
                "no-avatar-1",
                base_ms + 1_000,
            ),
            sample_msg(
                "ext_direct_no_avatar",
                "m_dna_2",
                "no-avatar-2",
                base_ms + 2_000,
            ),
        ],
    );

    let bound =
        v2_session::register_v2_driver(&h.ch, WS, &h.con, drv.clone(), Duration::from_secs(2))
            .await
            .expect("register driver");
    let cancel = CancellationToken::new();

    let pass1 = backfill_single_space(
        &h.ch,
        WS,
        &h.con,
        &bound,
        &RemoteSpaceId::from("ext_direct_no_avatar"),
        base_ms,
        base_ms + 100_000,
        HistoryOrder::Asc,
        50,
        2,
        Duration::from_secs(2),
        &cancel,
        "cursor_reset",
    )
    .await;
    assert_eq!(pass1.status, SpaceBackfillStatus::Ok);
    assert_eq!(pass1.recovered, 2);
    assert_eq!(pass1.alias_resolved, 0);
    assert_eq!(pass1.dropped_unexpected_space, 0);

    wait_for_completed_get_space(&drv, "ext_direct_no_avatar", 1).await;
    // Poll across a quiet window so `run_group_avatar_backfill` can settle
    // `AvatarBackfillGuard::finish(Absent)` (atomic transition from `in_flight` to `cooldowns`)
    // while failing immediately if a duplicate `get_space` arrives.
    assert_get_space_stays(
        &drv,
        "exact-match missing-avatar backfill must issue at most 1 off-loop get_space across a page",
        |calls| {
            calls
                .iter()
                .filter(|s| s.as_str() == "ext_direct_no_avatar")
                .count()
                == 1
        },
    )
    .await;

    drv.set_history(
        "ext_direct_no_avatar",
        vec![
            sample_msg(
                "ext_direct_no_avatar",
                "m_dna_1",
                "no-avatar-1",
                base_ms + 1_000,
            ),
            sample_msg(
                "ext_direct_no_avatar",
                "m_dna_2",
                "no-avatar-2",
                base_ms + 2_000,
            ),
            sample_msg(
                "ext_direct_no_avatar",
                "m_dna_3",
                "no-avatar-3",
                base_ms + 3_000,
            ),
        ],
    );
    let pass2 = backfill_single_space(
        &h.ch,
        WS,
        &h.con,
        &bound,
        &RemoteSpaceId::from("ext_direct_no_avatar"),
        base_ms,
        base_ms + 100_000,
        HistoryOrder::Asc,
        50,
        2,
        Duration::from_secs(2),
        &cancel,
        "cursor_reset",
    )
    .await;
    assert_eq!(pass2.status, SpaceBackfillStatus::Ok);
    assert_eq!(pass2.recovered, 1);
    assert_eq!(pass2.duplicates, 2);
    assert_eq!(pass2.alias_resolved, 0);
    assert_eq!(pass2.dropped_unexpected_space, 0);

    assert_get_space_stays(
        &drv,
        "absent cooldown must keep missing-avatar group backfill bounded to 1 get_space across passes",
        |calls| {
            calls
                .iter()
                .filter(|s| s.as_str() == "ext_direct_no_avatar")
                .count()
                == 1
        },
    )
    .await;
}
