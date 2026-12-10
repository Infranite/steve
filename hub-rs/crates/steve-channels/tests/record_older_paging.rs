//! Integration tests for bounded, single-flight, member-accessible backward record paging
//! (`history_paging`, `conv_record::RecordQuery::validate_remote`, and `Channels::older_history_*`).

#[path = "support/digest_env.rs"]
mod digest_env;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use digest_env::TestEnv;
use steve_channel_api::{
    AckBatchReq, ActorOrigin, CapabilityGapReason, CapabilityState, ChannelCapabilities,
    ChannelDriver, ChannelError, ChannelErrorCode, ChannelHello, CloseTurnReq,
    ConfigureCapabilitiesReq, DeleteMessageReq, DepartmentListPage, DepartmentListReq,
    DepartmentMembersReq, DirectoryLookupReq, DirectoryLookupRes, DirectorySearchReq,
    DirectorySelfContext, DisconnectReq, DisconnectRes, DriverHealth, EditMessageReq, EditReceipt,
    ErrorScope, ExpandForwardReq, ExternalBoundary, ForwardedBundle, GetMessagesReq, HistoryOrder,
    HistoryPage, HistoryReq, InboundBatch, InteractionAck, InteractionId, MarkReadReq,
    MediaDownloadReq, MediaPayload, MediaUploadReq, MediaUploadRes, MemberListPage, MemberListReq,
    MessageContent, MessageCreatedEvent, MessageLocator, MessageReceipt, OpenDirectSpaceReq,
    OpenTurnReq, OrgPersonPage, PlatformMessageId, PrincipalRef, ProactiveNotifyReq,
    ProfileCallReq, ProfileCallRes, ProfileLookupReq, ProfileLookupRes, PromptApprovalReq,
    PromptHumanInputReq, ReactionReceipt, ReactionReq, RemoteSpaceId, RetryDirective, SearchReq,
    SendMessageReq, SettleApprovalReq, SettleHumanInputReq, SpaceKind as V2SpaceKind,
    SpaceListPage, SpaceListReq, SpaceMetadata, SubscribeReq, SubscribeRes, ThreadHistoryReq,
    TimestampMs, TurnEventReq, TurnHandle, TurnReceipt, TypingReq,
};
use steve_channels::conv_record::{self, RECORD_PAGE, RecordQuery};
use steve_channels::conversations::{Thread, conv_space};
use steve_channels::fake::channel::FakeChannel;
use steve_channels::fake::v2::{CapabilityProfile, DEFAULT_PEER_ID, FakeChannelDriver};
use steve_channels::history_paging::{
    OLDER_HISTORY_MAX_LIMIT, REMOTE_PAGE_TOKEN_MAX_BYTES, RemoteBeforeCursor, RemoteHistoryStatus,
};
use steve_channels::{Channels, messages, v2_session};
use steve_flow::testkit::FakeCore;
use steve_flow::{FlowSetup, LinearExecutor};
use steve_modules::Clock;
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::testkit::{ME, OTHER, WS, WS2, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_store::Store;
use steve_store::base::Viewer;
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc};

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

type HistoryCall = (String, i64, i64, HistoryOrder, Option<String>);

struct PagingTestDriver {
    inner: Arc<FakeChannelDriver>,
    paged_history: Mutex<HashMap<String, Vec<MessageCreatedEvent>>>,
    token_mode: Mutex<HashSet<String>>,
    custom_pages: Mutex<HashMap<(String, Option<String>), HistoryPage>>,
    force_complete: Mutex<HashMap<String, bool>>,
    fail_spaces: Mutex<HashMap<String, ChannelError>>,
    space_meta: Mutex<HashMap<String, SpaceMetadata>>,
    calls: Mutex<Vec<HistoryCall>>,
    gate: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
    active: AtomicUsize,
    max_active: AtomicUsize,
}

impl PagingTestDriver {
    fn new(profile: CapabilityProfile) -> Self {
        Self {
            inner: Arc::new(FakeChannelDriver::new(profile)),
            paged_history: Mutex::new(HashMap::new()),
            token_mode: Mutex::new(HashSet::new()),
            custom_pages: Mutex::new(HashMap::new()),
            force_complete: Mutex::new(HashMap::new()),
            fail_spaces: Mutex::new(HashMap::new()),
            space_meta: Mutex::new(HashMap::new()),
            calls: Mutex::new(Vec::new()),
            gate: Mutex::new(None),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
        }
    }

    fn set_history(&self, ext_id: &str, msgs: Vec<MessageCreatedEvent>, use_tokens: bool) {
        self.paged_history
            .lock()
            .unwrap()
            .insert(ext_id.to_owned(), msgs);
        let mut tm = self.token_mode.lock().unwrap();
        if use_tokens {
            tm.insert(ext_id.to_owned());
        } else {
            tm.remove(ext_id);
        }
    }

    fn calls_for(&self, ext_id: &str) -> Vec<HistoryCall> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(s, ..)| s == ext_id)
            .cloned()
            .collect()
    }
}

#[async_trait]
impl ChannelDriver for PagingTestDriver {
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
        if let Some(meta) = self.space_meta.lock().unwrap().get(space_id.as_str()) {
            return Ok(meta.clone());
        }
        self.inner.get_space(space_id).await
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
        struct Guard<'a>(&'a AtomicUsize);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        let _guard = Guard(&self.active);
        let mut prev = self.max_active.load(Ordering::SeqCst);
        while now > prev {
            match self.max_active.compare_exchange_weak(
                prev,
                now,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(cur) => prev = cur,
            }
        }

        self.calls.lock().unwrap().push((
            req.space_id.as_str().to_owned(),
            req.from_ms.as_i64(),
            req.to_ms.as_i64(),
            req.order,
            req.page_token.clone(),
        ));
        let gate = self.gate.lock().unwrap().take();
        if let Some((entered, release)) = gate {
            let wait = release.notified();
            tokio::pin!(wait);
            wait.as_mut().enable();
            entered.notify_one();
            wait.await;
        }
        if let Some(err) = self
            .fail_spaces
            .lock()
            .unwrap()
            .get(req.space_id.as_str())
            .cloned()
        {
            return Err(err);
        }
        if let Some(p) = self
            .custom_pages
            .lock()
            .unwrap()
            .get(&(req.space_id.as_str().to_owned(), req.page_token.clone()))
            .cloned()
        {
            return Ok(p);
        }
        let page = {
            let map = self.paged_history.lock().unwrap();
            map.get(req.space_id.as_str()).map(|all| {
                let mut filtered: Vec<MessageCreatedEvent> = all
                    .iter()
                    .filter(|m| m.created_at >= req.from_ms && m.created_at < req.to_ms)
                    .cloned()
                    .collect();
                filtered.sort_by_key(|m| m.created_at);
                if req.order == HistoryOrder::Desc {
                    filtered.reverse();
                }
                let use_tokens = self
                    .token_mode
                    .lock()
                    .unwrap()
                    .contains(req.space_id.as_str());
                let lim = req.limit.clamp(1, OLDER_HISTORY_MAX_LIMIT as u32) as usize;
                let offset = req
                    .page_token
                    .as_deref()
                    .and_then(|t| t.strip_prefix("tok:"))
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(0);
                let end = offset.saturating_add(lim).min(filtered.len());
                let messages = if offset < filtered.len() {
                    filtered[offset..end].to_vec()
                } else {
                    Vec::new()
                };
                let next_page_token = if use_tokens && end < filtered.len() {
                    Some(format!("tok:{end}"))
                } else {
                    None
                };
                let complete = self
                    .force_complete
                    .lock()
                    .unwrap()
                    .get(req.space_id.as_str())
                    .copied()
                    .unwrap_or(true);
                HistoryPage {
                    messages,
                    next_page_token,
                    complete,
                }
            })
        };
        if let Some(p) = page {
            return Ok(p);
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
    con_bot: String,
    con_me_personal: String,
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
    let (con_bot, _) =
        FakeChannel::seed_connection(env.store(), &caller(WS, ME), None).expect("bot conn");
    let (con_me_personal, _) =
        FakeChannel::seed_connection(env.store(), &caller(WS, ME), Some("me_handle"))
            .expect("personal conn");
    // `TestEnv::new` already seeds `OTHER` as a non-owner member in `WS`; assert that invariant.
    assert_eq!(
        env.store()
            .read(|r| steve_store::Members::new(r).role(WS, OTHER))
            .expect("role read")
            .as_deref(),
        Some("member")
    );
    Harness {
        env,
        _keys: keys,
        ch,
        con_bot,
        con_me_personal,
    }
}

fn seed_space(store: &Store, con: &str, space_id: &str, ext_id: &str, kind: &str, name: &str) {
    steve_store::testkit::channels::seed_space_with_identity(
        store,
        space_id,
        WS,
        FakeChannel::SYSTEM,
        Some(con),
        kind,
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

fn mk_msg(space_ext: &str, id: &str, text: &str, at_ms: i64) -> MessageCreatedEvent {
    MessageCreatedEvent {
        locator: MessageLocator {
            space_id: RemoteSpaceId::from(space_ext),
            source_id: None,
            platform_id: Some(PlatformMessageId::from(id)),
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

async fn seed_local_msg(
    ch: &Channels,
    bound: &Arc<steve_channels::drivers::BoundDriver>,
    ext_id: &str,
    msg_id: &str,
    text: &str,
    at_ms: i64,
) {
    let env = steve_channel_api::InboundEnvelope {
        event_id: steve_channel_api::EventId::new(format!("seed:{ext_id}:{msg_id}")),
        cursor: None,
        occurred_at: TimestampMs::new(at_ms),
        time_precision_ms: 1000,
        received_at: TimestampMs::new(ch.now()),
        payload: steve_channel_api::InboundEvent::MessageCreated(mk_msg(
            ext_id, msg_id, text, at_ms,
        )),
    };
    steve_channels::inbound_v2::handle_envelope_with_timeout(
        ch,
        WS,
        bound,
        env,
        Duration::from_secs(2),
    )
    .await
    .expect("seed local");
}

#[tokio::test(flavor = "multi_thread")]
async fn record_query_remote_validation_rejects_invalid_combinations() {
    assert!(RecordQuery::default().validate_remote().is_ok());

    let no_flag = RecordQuery {
        remote_before: Some(1000),
        ..Default::default()
    };
    assert!(no_flag.validate_remote().is_err());

    let tok_no_flag = RecordQuery {
        remote_page_token: Some("tok".into()),
        ..Default::default()
    };
    assert!(tok_no_flag.validate_remote().is_err());

    let with_after = RecordQuery {
        after: Some(10),
        after_id: Some("cm_1".into()),
        include_remote: Some(true),
        ..Default::default()
    };
    assert!(with_after.validate_remote().is_err());

    let with_around = RecordQuery {
        around: Some("cm_1".into()),
        include_remote: Some(true),
        ..Default::default()
    };
    assert!(with_around.validate_remote().is_err());

    let non_positive = RecordQuery {
        include_remote: Some(true),
        remote_before: Some(0),
        ..Default::default()
    };
    assert!(non_positive.validate_remote().is_err());

    let blank_tok = RecordQuery {
        include_remote: Some(true),
        remote_before: Some(1000),
        remote_page_token: Some("   ".into()),
        ..Default::default()
    };
    assert!(blank_tok.validate_remote().is_err());

    let huge_tok = RecordQuery {
        include_remote: Some(true),
        remote_before: Some(1000),
        remote_page_token: Some("x".repeat(REMOTE_PAGE_TOKEN_MAX_BYTES + 1)),
        ..Default::default()
    };
    assert!(huge_tok.validate_remote().is_err());

    let valid = RecordQuery {
        include_remote: Some(true),
        remote_before: Some(1000),
        remote_page_token: Some("tok_ok".into()),
        ..Default::default()
    };
    assert!(valid.validate_remote().is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn backward_paging_covers_local_over_100_remote_over_7d_member_access_isolation_coalescing_and_errors()
 {
    let h = setup();
    let now = h.env.clock.now();
    let day = 86_400_000i64;
    let member_viewer = Viewer::bare(WS, OTHER);
    let cross_ws_viewer = Viewer::bare(WS2, OTHER);

    let drv = Arc::new(PagingTestDriver::new(CapabilityProfile::FullBot));
    let bound =
        v2_session::register_v2_driver(&h.ch, WS, &h.con_bot, drv.clone(), Duration::from_secs(2))
            .await
            .expect("register bot");

    // 1) >100 local messages page cleanly with zero list_history RPCs.
    seed_space(
        h.env.store(),
        &h.con_bot,
        "spc_local_many",
        "ext_local_many",
        "group",
        "Busy Group",
    );
    for i in 0..105 {
        seed_local_msg(
            &h.ch,
            &bound,
            "ext_local_many",
            &format!("lm_{i:03}"),
            &format!("local-{i}"),
            now - 1_000_000 + (i as i64) * 1_000,
        )
        .await;
    }
    let page1 = conv_record::record_local(
        h.env.store(),
        WS,
        &member_viewer,
        &conv_space("spc_local_many"),
        &RecordQuery {
            limit: Some(RECORD_PAGE),
            ..Default::default()
        },
    )
    .expect("local page 1");
    assert!(page1.has_more);
    assert_eq!(page1.record_count, 100);
    let next_before = page1.body["next"]["before"].as_i64().unwrap();
    let next_id = page1.body["next"]["before_id"].as_str().unwrap().to_owned();
    let page2 = conv_record::record_local(
        h.env.store(),
        WS,
        &member_viewer,
        &conv_space("spc_local_many"),
        &RecordQuery {
            before: Some(next_before),
            before_id: Some(next_id),
            limit: Some(RECORD_PAGE),
            ..Default::default()
        },
    )
    .expect("local page 2");
    assert!(!page2.has_more);
    assert_eq!(page2.record_count, 5);
    assert!(drv.calls.lock().unwrap().is_empty());

    // 2) Remote >7-day messages accessible to a regular workspace member (`OTHER`), token-paginated -> Exhausted -> cached 0-RPC probe.
    seed_space(
        h.env.store(),
        &h.con_bot,
        "spc_remote_tok",
        "ext_remote_tok",
        "group",
        "Token Archive Group",
    );
    let local_t = now - 60_000;
    seed_local_msg(
        &h.ch,
        &bound,
        "ext_remote_tok",
        "m_recent",
        "today",
        local_t,
    )
    .await;
    let old_base = now - 14 * day; // 14 days old (>7-day backfill cap!).
    drv.set_history(
        "ext_remote_tok",
        vec![
            mk_msg("ext_remote_tok", "m_14d_1", "archive-1", old_base),
            mk_msg("ext_remote_tok", "m_14d_2", "archive-2", old_base + 1_000),
            mk_msg("ext_remote_tok", "m_14d_3", "archive-3", old_base + 2_000),
        ],
        true,
    );
    // Zero-RPC probe confirms remote history may exist.
    let probe0 =
        h.ch.older_history_probe(&member_viewer, "spc_remote_tok", Some(local_t))
            .await
            .expect("probe");
    assert!(probe0.remote_more);
    assert!(!probe0.history_end);
    assert!(drv.calls_for("ext_remote_tok").is_empty());

    // Cross-workspace or non-member denied with NotFound and 0 RPCs.
    assert!(
        h.ch.older_history_fetch(
            &cross_ws_viewer,
            "spc_remote_tok",
            RemoteBeforeCursor {
                before_ms: local_t,
                page_token: None,
            },
            2,
        )
        .await
        .is_err()
    );
    assert!(drv.calls_for("ext_remote_tok").is_empty());

    let fetch1 =
        h.ch.older_history_fetch(
            &member_viewer,
            "spc_remote_tok",
            RemoteBeforeCursor {
                before_ms: local_t,
                page_token: None,
            },
            2,
        )
        .await
        .expect("fetch1");
    assert_eq!(fetch1.remote_status, RemoteHistoryStatus::Fetched);
    assert!(fetch1.remote_more);
    assert!(!fetch1.history_end);
    let tok = fetch1
        .remote_next
        .as_ref()
        .and_then(|c| c.page_token.clone())
        .expect("page_token");

    let fetch2 =
        h.ch.older_history_fetch(
            &member_viewer,
            "spc_remote_tok",
            RemoteBeforeCursor {
                before_ms: local_t,
                page_token: Some(tok),
            },
            2,
        )
        .await
        .expect("fetch2");
    assert_eq!(fetch2.remote_status, RemoteHistoryStatus::Exhausted);
    assert!(!fetch2.remote_more);
    assert!(fetch2.history_end);
    assert!(fetch2.remote_next.is_none());

    let stored = messages::page_before(h.env.store(), "spc_remote_tok", OTHER, None, 20).unwrap();
    assert_eq!(stored.len(), 4);
    assert!(
        stored
            .iter()
            .filter(|m| m.text.as_deref() != Some("today"))
            .all(|m| m.history.as_deref() == Some("before") || m.history.is_some()),
        "recovered remote rows should be marked as history backfill without re-triggering"
    );

    // OP-1: Token-driven `fetch2` must NOT poison the shared exhausted cache for `page_token: None`!
    let rpc_after_tok = drv.calls_for("ext_remote_tok").len();
    let probe_not_poisoned =
        h.ch.older_history_probe(&member_viewer, "spc_remote_tok", Some(local_t))
            .await
            .expect("probe after token fetch");
    assert_eq!(probe_not_poisoned.remote_status, RemoteHistoryStatus::Idle);
    assert!(probe_not_poisoned.remote_more);
    assert!(!probe_not_poisoned.history_end);

    // Now trigger a clean no-token exhausted fetch at `old_base`, which warms the TTL cache.
    let fetch_clean_exhausted =
        h.ch.older_history_fetch(
            &member_viewer,
            "spc_remote_tok",
            RemoteBeforeCursor {
                before_ms: old_base,
                page_token: None,
            },
            2,
        )
        .await
        .expect("clean no-token exhausted fetch");
    assert_eq!(
        fetch_clean_exhausted.remote_status,
        RemoteHistoryStatus::Exhausted
    );
    assert!(fetch_clean_exhausted.history_end);
    assert_eq!(drv.calls_for("ext_remote_tok").len(), rpc_after_tok + 1);

    // Repeat probe / fetch at <= old_base hits exhausted TTL cache with 0 extra RPCs.
    let rpc_after_clean = drv.calls_for("ext_remote_tok").len();
    let probe_cached =
        h.ch.older_history_probe(&member_viewer, "spc_remote_tok", Some(old_base))
            .await
            .expect("cached probe");
    assert_eq!(probe_cached.remote_status, RemoteHistoryStatus::Exhausted);
    assert!(probe_cached.history_end);
    let fetch_cached =
        h.ch.older_history_fetch(
            &member_viewer,
            "spc_remote_tok",
            RemoteBeforeCursor {
                before_ms: old_base,
                page_token: None,
            },
            2,
        )
        .await
        .expect("cached fetch");
    assert_eq!(fetch_cached.remote_status, RemoteHistoryStatus::Exhausted);
    assert_eq!(drv.calls_for("ext_remote_tok").len(), rpc_after_clean);

    // 3) No-token descending truncated driver advances `before_ms`, hits end on short page,
    //    and breaks timestamp-tie infinite loops cleanly.
    seed_space(
        h.env.store(),
        &h.con_bot,
        "spc_notok",
        "ext_notok",
        "group",
        "No-Token Group",
    );
    seed_local_msg(&h.ch, &bound, "ext_notok", "nt_now", "now", now - 10_000).await;
    drv.set_history(
        "ext_notok",
        vec![
            mk_msg("ext_notok", "nt_1", "n1", now - 40_000),
            mk_msg("ext_notok", "nt_2", "n2", now - 30_000),
            mk_msg("ext_notok", "nt_3", "n3", now - 20_000),
        ],
        false,
    );
    let nt1 =
        h.ch.older_history_fetch(
            &member_viewer,
            "spc_notok",
            RemoteBeforeCursor {
                before_ms: now - 10_000,
                page_token: None,
            },
            2,
        )
        .await
        .expect("nt1");
    assert_eq!(nt1.remote_status, RemoteHistoryStatus::Fetched);
    assert_eq!(nt1.remote_next.as_ref().unwrap().before_ms, now - 30_000);
    let nt2 =
        h.ch.older_history_fetch(&member_viewer, "spc_notok", nt1.remote_next.unwrap(), 2)
            .await
            .expect("nt2");
    assert_eq!(nt2.remote_status, RemoteHistoryStatus::Fetched);
    assert_eq!(nt2.remote_next.as_ref().unwrap().before_ms, now - 40_000);
    let nt3 =
        h.ch.older_history_fetch(&member_viewer, "spc_notok", nt2.remote_next.unwrap(), 2)
            .await
            .expect("nt3");
    assert_eq!(nt3.remote_status, RemoteHistoryStatus::Exhausted);
    assert!(nt3.history_end);

    // Timestamp-tie guard: 3 messages all sharing identical timestamp `tie_ms` with `limit=2`
    // and no `page_token` must not infinite-loop.
    seed_space(
        h.env.store(),
        &h.con_bot,
        "spc_tie",
        "ext_tie",
        "group",
        "Timestamp Tie Group",
    );
    let tie_ms = now - 500_000;
    drv.set_history(
        "ext_tie",
        vec![
            mk_msg("ext_tie", "t_a", "a", tie_ms),
            mk_msg("ext_tie", "t_b", "b", tie_ms),
            mk_msg("ext_tie", "t_c", "c", tie_ms),
        ],
        false,
    );
    let tie_res =
        h.ch.older_history_fetch(
            &member_viewer,
            "spc_tie",
            RemoteBeforeCursor {
                before_ms: tie_ms,
                page_token: None,
            },
            2,
        )
        .await
        .expect("tie res");
    assert_eq!(tie_res.remote_status, RemoteHistoryStatus::Exhausted);
    assert_eq!(drv.calls_for("ext_tie").len(), 1);

    // 4) Single-flight coalescing: 2 concurrent callers trigger only 1 RPC.
    seed_space(
        h.env.store(),
        &h.con_bot,
        "spc_sf",
        "ext_sf",
        "group",
        "Single Flight Group",
    );
    drv.set_history(
        "ext_sf",
        vec![mk_msg("ext_sf", "sf_1", "sf", now - 200_000)],
        false,
    );
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    *drv.gate.lock().unwrap() = Some((entered.clone(), release.clone()));
    let c1 = RemoteBeforeCursor {
        before_ms: now - 100_000,
        page_token: None,
    };
    let fut1 =
        h.ch.older_history_fetch(&member_viewer, "spc_sf", c1.clone(), 50);
    let ch2 = h.ch.clone();
    let mv2 = member_viewer.clone();
    let fut2 = tokio::spawn(async move { ch2.older_history_fetch(&mv2, "spc_sf", c1, 50).await });
    entered.notified().await;
    release.notify_one();
    let (r1, r2) = tokio::join!(fut1, fut2);
    assert!(r1.is_ok());
    assert!(r2.unwrap().is_ok());
    assert_eq!(drv.calls_for("ext_sf").len(), 1);
    assert_eq!(drv.max_active.load(Ordering::SeqCst), 1);

    // 5) Transient driver error returns Error, keeps retryable, and recovery succeeds.
    seed_space(
        h.env.store(),
        &h.con_bot,
        "spc_retry",
        "ext_retry",
        "group",
        "Retry Group",
    );
    drv.set_history(
        "ext_retry",
        vec![mk_msg("ext_retry", "rt_1", "recovered", now - 300_000)],
        false,
    );
    drv.fail_spaces.lock().unwrap().insert(
        "ext_retry".into(),
        ChannelError::simple(
            ChannelErrorCode::NetworkTimeout,
            RetryDirective::Backoff,
            ErrorScope::TargetSpace,
        ),
    );
    let err_res =
        h.ch.older_history_fetch(
            &member_viewer,
            "spc_retry",
            RemoteBeforeCursor {
                before_ms: now - 100_000,
                page_token: None,
            },
            50,
        )
        .await
        .expect("err res");
    assert_eq!(err_res.remote_status, RemoteHistoryStatus::Error);
    assert!(err_res.remote_more);
    assert!(!err_res.history_end);

    drv.fail_spaces.lock().unwrap().remove("ext_retry");
    let rec_res =
        h.ch.older_history_fetch(
            &member_viewer,
            "spc_retry",
            err_res.remote_next.unwrap(),
            50,
        )
        .await
        .expect("recovered after error");
    assert_eq!(rec_res.remote_status, RemoteHistoryStatus::Exhausted);
    assert!(rec_res.history_end);
    assert_eq!(
        messages::page_before(h.env.store(), "spc_retry", OTHER, None, 10)
            .unwrap()
            .len(),
        1
    );

    // 6) Private-connection isolation & unsupported capability return Unsupported with 0 RPCs.
    let mut unsup_caps = CapabilityProfile::MinimalTextOnly.capabilities();
    unsup_caps.history = CapabilityState::unavailable(CapabilityGapReason::PlatformUnsupported);
    let drv_personal = Arc::new(PagingTestDriver::new(CapabilityProfile::DelegatedUser));
    let bound_personal = v2_session::register_v2_driver(
        &h.ch,
        WS,
        &h.con_me_personal,
        drv_personal.clone(),
        Duration::from_secs(2),
    )
    .await
    .expect("register personal");
    seed_space(
        h.env.store(),
        &h.con_me_personal,
        "spc_me_dm",
        "ext_me_dm",
        "dm",
        "Personal DM",
    );
    seed_local_msg(
        &h.ch,
        &bound_personal,
        "ext_me_dm",
        "dm_1",
        "secret",
        now - 10_000,
    )
    .await;
    // OTHER cannot page through ME's personal connection.
    let iso =
        h.ch.older_history_fetch(
            &member_viewer,
            "spc_me_dm",
            RemoteBeforeCursor {
                before_ms: now - 10_000,
                page_token: None,
            },
            50,
        )
        .await
        .expect("isolated");
    assert_eq!(iso.remote_status, RemoteHistoryStatus::Unsupported);
    assert!(drv_personal.calls_for("ext_me_dm").is_empty());

    // Unsupported driver returns history_end=true and 0 RPCs.
    let (con_unsup, _) =
        FakeChannel::seed_bot_connection(h.env.store(), &caller(WS, ME), "bot_unsup", "NoHist")
            .unwrap();
    let drv_unsup = Arc::new(PagingTestDriver::new(CapabilityProfile::MinimalTextOnly));
    drv_unsup.inner.set_capabilities(unsup_caps);
    let _ = v2_session::register_v2_driver(
        &h.ch,
        WS,
        &con_unsup,
        drv_unsup.clone(),
        Duration::from_secs(2),
    )
    .await
    .expect("reg unsup");
    seed_space(
        h.env.store(),
        &con_unsup,
        "spc_unsup",
        "ext_unsup",
        "group",
        "Unsupported",
    );
    let unsup_res =
        h.ch.older_history_probe(&member_viewer, "spc_unsup", Some(now))
            .await
            .expect("unsup probe");
    assert_eq!(unsup_res.remote_status, RemoteHistoryStatus::Unsupported);
    assert!(unsup_res.history_end);
    assert!(drv_unsup.calls_for("ext_unsup").is_empty());

    // 7) Canonical space alias in remote paging is accepted and routed to canonical space.
    seed_space(
        h.env.store(),
        &h.con_bot,
        "spc_alias_old",
        "ext_alias_old",
        "group",
        "",
    );
    seed_space(
        h.env.store(),
        &h.con_bot,
        "spc_alias_canon",
        "ext_alias_canon",
        "group",
        "Canonical Group",
    );
    drv.space_meta.lock().unwrap().insert(
        "ext_alias_old".into(),
        SpaceMetadata {
            space_id: RemoteSpaceId::from("ext_alias_canon"),
            kind: V2SpaceKind::Group,
            name: "Canonical Group".into(),
            topic: None,
            avatar_url: None,
            avatar_asset_id: None,
            member_count: Some(4),
            human_member_count: Some(3),
            bot_member_count: Some(1),
            external_boundary: ExternalBoundary::InternalOnly,
            shared_space_key: Some("ext_alias_canon".into()),
            archived: false,
            native_url: None,
        },
    );
    drv.set_history(
        "ext_alias_old",
        vec![mk_msg(
            "ext_alias_canon",
            "al_1",
            "alias-oldest",
            now - 800_000,
        )],
        false,
    );
    let alias_res =
        h.ch.older_history_fetch(
            &member_viewer,
            "spc_alias_old",
            RemoteBeforeCursor {
                before_ms: now - 100_000,
                page_token: None,
            },
            50,
        )
        .await
        .expect("alias fetch");
    assert_eq!(alias_res.remote_status, RemoteHistoryStatus::Exhausted);
    assert_eq!(
        messages::page_before(h.env.store(), "spc_alias_canon", OTHER, None, 10)
            .unwrap()
            .len(),
        1
    );

    // 8) OP-1: Arbitrary caller-supplied `page_token` or future `before_ms > now` must NEVER poison
    //    the workspace-shared 10-minute `exhausted` cache.
    seed_space(
        h.env.store(),
        &h.con_bot,
        "spc_poison",
        "ext_poison",
        "group",
        "Poison Guard Group",
    );
    seed_local_msg(&h.ch, &bound, "ext_poison", "ps_now", "today", now - 5_000).await;
    drv.set_history(
        "ext_poison",
        vec![mk_msg(
            "ext_poison",
            "ps_old",
            "real archive",
            now - 900_000,
        )],
        true,
    );
    drv.custom_pages.lock().unwrap().insert(
        ("ext_poison".into(), Some("bogus_tail".into())),
        HistoryPage {
            messages: Vec::new(),
            next_page_token: None,
            complete: true,
        },
    );
    let bogus_tok_res =
        h.ch.older_history_fetch(
            &member_viewer,
            "spc_poison",
            RemoteBeforeCursor {
                before_ms: now - 5_000,
                page_token: Some("bogus_tail".into()),
            },
            10,
        )
        .await
        .expect("bogus tok");
    assert_eq!(bogus_tok_res.remote_status, RemoteHistoryStatus::Exhausted);

    // Future `before_ms > now` with no page returning Exhausted must also not poison `<= now`.
    let future_probe = now + 86_400_000;
    {
        let mut custom = drv.custom_pages.lock().unwrap();
        custom.insert(
            ("ext_poison".into(), None),
            HistoryPage {
                messages: Vec::new(),
                next_page_token: None,
                complete: true,
            },
        );
    }
    let future_res =
        h.ch.older_history_fetch(
            &member_viewer,
            "spc_poison",
            RemoteBeforeCursor {
                before_ms: future_probe,
                page_token: None,
            },
            10,
        )
        .await
        .expect("future before");
    assert_eq!(future_res.remote_status, RemoteHistoryStatus::Exhausted);
    drv.custom_pages
        .lock()
        .unwrap()
        .remove(&("ext_poison".into(), None));

    // Subsequent clean member fetch (`before_ms <= now`, `page_token: None`) still calls driver
    // and recovers `ps_old`!
    let clean_probe =
        h.ch.older_history_probe(&member_viewer, "spc_poison", Some(now - 5_000))
            .await
            .expect("probe unpoisoned");
    assert!(clean_probe.remote_more);
    assert!(!clean_probe.history_end);
    let clean_fetch =
        h.ch.older_history_fetch(
            &member_viewer,
            "spc_poison",
            RemoteBeforeCursor {
                before_ms: now - 5_000,
                page_token: None,
            },
            10,
        )
        .await
        .expect("clean recovery");
    assert!(
        messages::page_before(h.env.store(), "spc_poison", OTHER, None, 10)
            .unwrap()
            .iter()
            .any(|m| m.text.as_deref() == Some("real archive"))
    );
    assert_eq!(clean_fetch.remote_status, RemoteHistoryStatus::Exhausted);

    // 9) OP-2: Empty filtered page that still carries a distinct `next_page_token` continues paging
    //    instead of falsely declaring Exhausted.
    seed_space(
        h.env.store(),
        &h.con_bot,
        "spc_empty_tok",
        "ext_empty_tok",
        "group",
        "Filtered Empty Page Group",
    );
    seed_local_msg(
        &h.ch,
        &bound,
        "ext_empty_tok",
        "et_now",
        "today",
        now - 5_000,
    )
    .await;
    {
        let mut custom = drv.custom_pages.lock().unwrap();
        custom.insert(
            ("ext_empty_tok".into(), None),
            HistoryPage {
                messages: Vec::new(),
                next_page_token: Some("tok_page2".into()),
                complete: true,
            },
        );
        custom.insert(
            ("ext_empty_tok".into(), Some("tok_page2".into())),
            HistoryPage {
                messages: vec![mk_msg(
                    "ext_empty_tok",
                    "et_real_old",
                    "survived system filter",
                    now - 700_000,
                )],
                next_page_token: None,
                complete: true,
            },
        );
    }
    let emp_res =
        h.ch.older_history_fetch(
            &member_viewer,
            "spc_empty_tok",
            RemoteBeforeCursor {
                before_ms: now - 5_000,
                page_token: None,
            },
            10,
        )
        .await
        .expect("empty filtered page fetch");
    assert_eq!(emp_res.remote_status, RemoteHistoryStatus::Exhausted);
    assert_eq!(drv.calls_for("ext_empty_tok").len(), 2);
    assert!(
        messages::page_before(h.env.store(), "spc_empty_tok", OTHER, None, 10)
            .unwrap()
            .iter()
            .any(|m| m.text.as_deref() == Some("survived system filter"))
    );

    // 3 consecutive empty filtered pages with distinct tokens returns `Fetched` with the next token
    // (bounded by `OLDER_HISTORY_MAX_PAGES_PER_REQUEST = 3`), NOT `Exhausted`; a repeated token
    // still terminates cleanly as `Exhausted`.
    seed_space(
        h.env.store(),
        &h.con_bot,
        "spc_empty_loop",
        "ext_empty_loop",
        "group",
        "Empty Loop Bounded Group",
    );
    {
        let mut custom = drv.custom_pages.lock().unwrap();
        custom.insert(
            ("ext_empty_loop".into(), None),
            HistoryPage {
                messages: Vec::new(),
                next_page_token: Some("tok_e1".into()),
                complete: true,
            },
        );
        custom.insert(
            ("ext_empty_loop".into(), Some("tok_e1".into())),
            HistoryPage {
                messages: Vec::new(),
                next_page_token: Some("tok_e2".into()),
                complete: true,
            },
        );
        custom.insert(
            ("ext_empty_loop".into(), Some("tok_e2".into())),
            HistoryPage {
                messages: Vec::new(),
                next_page_token: Some("tok_e3".into()),
                complete: true,
            },
        );
        custom.insert(
            ("ext_empty_loop".into(), Some("tok_e3".into())),
            HistoryPage {
                messages: Vec::new(),
                next_page_token: Some("tok_e3".into()),
                complete: true,
            },
        );
    }
    let emp3 =
        h.ch.older_history_fetch(
            &member_viewer,
            "spc_empty_loop",
            RemoteBeforeCursor {
                before_ms: now - 5_000,
                page_token: None,
            },
            10,
        )
        .await
        .expect("3 empty filtered pages");
    assert_eq!(emp3.remote_status, RemoteHistoryStatus::Fetched);
    assert!(emp3.remote_more);
    assert_eq!(
        emp3.remote_next
            .as_ref()
            .and_then(|c| c.page_token.as_deref()),
        Some("tok_e3")
    );
    let emp_repeat =
        h.ch.older_history_fetch(
            &member_viewer,
            "spc_empty_loop",
            emp3.remote_next.unwrap(),
            10,
        )
        .await
        .expect("repeated token stops");
    assert_eq!(emp_repeat.remote_status, RemoteHistoryStatus::Exhausted);
    assert!(emp_repeat.history_end);
}
