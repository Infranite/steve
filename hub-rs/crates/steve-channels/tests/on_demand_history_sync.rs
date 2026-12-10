//! Production-shaped integration tests for incremental history recovery:
//! - Cursor-based `cursor_reset` lookback (`compute_cursor_reset_from_ms`) and `V2_GAP_BACKFILL_MAX_SPACES` (500)
//! - Empty-cursor `NULL` token baseline persistence & recovery on reconnect
//! - On-demand `sync_space_if_stale` (stale/empty fetch, fresh/cooldown skip, single-flight coalescing,
//!   generation mismatch rejection, background timeout continuation + `ChannelsEvent::Space`)
//! - Owner-only `POST /api/channels/connections/{id}/backfill` (authz, validation bounds, partial failure,
//!   durable `channel.backfill` audit log, no re-triggered automation)

#[path = "support/digest_env.rs"]
mod digest_env;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::Request;
use digest_env::TestEnv;
use serde_json::{Value, json};
use steve_channel_api::{
    AckBatchReq, ActorOrigin, CapabilityGapReason, CapabilityState, ChannelCapabilities,
    ChannelDriver, ChannelError, ChannelErrorCode, ChannelHello, CloseTurnReq,
    ConfigureCapabilitiesReq, DeleteMessageReq, DepartmentListPage, DepartmentListReq,
    DepartmentMembersReq, DirectoryLookupReq, DirectoryLookupRes, DirectorySearchReq,
    DirectorySelfContext, DisconnectReq, DisconnectRes, DriverHealth, EditMessageReq, EditReceipt,
    ErrorScope, EventId, ExpandForwardReq, ExternalBoundary, ForwardedBundle, GapScope,
    GetMessagesReq, HistoryOrder, HistoryPage, HistoryReq, InboundBatch, InteractionAck,
    InteractionId, MarkReadReq, MediaDownloadReq, MediaPayload, MediaUploadReq, MediaUploadRes,
    MemberListPage, MemberListReq, MessageContent, MessageCreatedEvent, MessageLocator,
    MessageReceipt, OpenDirectSpaceReq, OpenTurnReq, OrgPersonPage, PlatformMessageId,
    PrincipalRef, ProactiveNotifyReq, ProfileCallReq, ProfileCallRes, ProfileLookupReq,
    ProfileLookupRes, PromptApprovalReq, PromptHumanInputReq, ReactionReceipt, ReactionReq,
    RemoteSpaceId, RetryDirective, SearchReq, SendMessageReq, SettleApprovalReq,
    SettleHumanInputReq, SpaceKind as V2SpaceKind, SpaceListPage, SpaceListReq, SpaceMetadata,
    StreamGapEvent, StreamGapReason, SubscribeReq, SubscribeRes, SyncCursor, ThreadHistoryReq,
    TimestampMs, TurnEventReq, TurnHandle, TurnReceipt, TypingReq,
};
use steve_channels::conversations::Thread;
use steve_channels::fake::channel::FakeChannel;
use steve_channels::fake::v2::{CapabilityProfile, DEFAULT_PEER_ID, FakeChannelDriver};
use steve_channels::history_sync::{
    BACKFILL_MAX_PAGES, BACKFILL_MAX_RANGE_MS, BACKFILL_MAX_SPACES, SPACE_HISTORY_MAX_LOOKBACK_MS,
    SPACE_HISTORY_OVERLAP_MS, SpaceBackfillStatus, SpaceHistorySyncConfig, SpaceSyncOutcome,
};
use steve_channels::v2_session::{
    self, V2_BASELINE_RECONNECT_MIN_GAP, V2_CURSOR_CONTAINER, V2_CURSOR_RESET_DEFAULT_LOOKBACK_MS,
    V2_CURSOR_RESET_MAX_LOOKBACK_MS, V2_CURSOR_RESET_OVERLAP_MS, V2SessionConfig,
    compute_cursor_reset_from_ms,
};
use steve_channels::{Channels, channels_api, messages};
use steve_flow::testkit::FakeCore;
use steve_flow::{FlowSetup, LinearExecutor};
use steve_modules::Clock;
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::testkit::{ME, OTHER, WS, WS2, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_store::base::Viewer;
use steve_store::channel_positions::{self, ExternalCursor, SpaceSyncState, SpaceSyncTail};
use steve_store::{BusEvent, Store, StoreError};
use steve_types::ChannelsEvent;
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

#[derive(Default)]
struct RecordingThread {
    said: Mutex<Vec<String>>,
}

impl RecordingThread {
    fn said_count(&self) -> usize {
        self.said.lock().unwrap().len()
    }
}

impl Thread for RecordingThread {
    fn say(
        &self,
        _ws: &str,
        turn: steve_channels::conversations::Turn,
    ) -> Result<steve_channels::conversations::SayReceipt, String> {
        self.said.lock().unwrap().push(turn.space);
        Ok(steve_channels::conversations::SayReceipt::accepted(
            "m_unexpected",
        ))
    }
}

type RecordedHistoryCall = (String, i64, i64, HistoryOrder, Option<String>);

struct HistoryTestDriver {
    inner: Arc<FakeChannelDriver>,
    custom_history: Mutex<HashMap<String, Vec<MessageCreatedEvent>>>,
    unfiltered_spaces: Mutex<HashSet<String>>,
    duplicate_token_spaces: Mutex<HashSet<String>>,
    fail_spaces: Mutex<HashMap<String, ChannelError>>,
    subscribe_errors: Mutex<VecDeque<ChannelError>>,
    history_calls: Mutex<Vec<RecordedHistoryCall>>,
    acked_seqs: Mutex<Vec<u64>>,
    history_delay: Mutex<Option<Duration>>,
    mid_rpc_gate: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
    active_history_calls: AtomicUsize,
    max_concurrent_history_calls: AtomicUsize,
    history_call_exited: Notify,
}

impl HistoryTestDriver {
    fn new(profile: CapabilityProfile) -> Self {
        Self {
            inner: Arc::new(FakeChannelDriver::new(profile)),
            custom_history: Mutex::new(HashMap::new()),
            unfiltered_spaces: Mutex::new(HashSet::new()),
            duplicate_token_spaces: Mutex::new(HashSet::new()),
            fail_spaces: Mutex::new(HashMap::new()),
            subscribe_errors: Mutex::new(VecDeque::new()),
            history_calls: Mutex::new(Vec::new()),
            acked_seqs: Mutex::new(Vec::new()),
            history_delay: Mutex::new(None),
            mid_rpc_gate: Mutex::new(None),
            active_history_calls: AtomicUsize::new(0),
            max_concurrent_history_calls: AtomicUsize::new(0),
            history_call_exited: Notify::new(),
        }
    }

    fn set_space_history(&self, space_ext_id: &str, msgs: Vec<MessageCreatedEvent>) {
        self.custom_history
            .lock()
            .unwrap()
            .insert(space_ext_id.to_owned(), msgs);
    }

    fn set_ignore_from_ms(&self, space_ext_id: &str, ignore: bool) {
        let mut guard = self.unfiltered_spaces.lock().unwrap();
        if ignore {
            guard.insert(space_ext_id.to_owned());
        } else {
            guard.remove(space_ext_id);
        }
    }

    fn set_duplicate_token_space(&self, space_ext_id: &str, duplicate: bool) {
        let mut guard = self.duplicate_token_spaces.lock().unwrap();
        if duplicate {
            guard.insert(space_ext_id.to_owned());
        } else {
            guard.remove(space_ext_id);
        }
    }

    fn fail_space_history(&self, space_ext_id: &str, err: ChannelError) {
        self.fail_spaces
            .lock()
            .unwrap()
            .insert(space_ext_id.to_owned(), err);
    }

    fn push_subscribe_error(&self, err: ChannelError) {
        self.subscribe_errors.lock().unwrap().push_back(err);
    }

    fn history_calls(&self) -> Vec<RecordedHistoryCall> {
        self.history_calls.lock().unwrap().clone()
    }

    fn acked_seqs(&self) -> Vec<u64> {
        self.acked_seqs.lock().unwrap().clone()
    }

    fn max_concurrent_history_calls(&self) -> usize {
        self.max_concurrent_history_calls.load(Ordering::SeqCst)
    }

    fn history_calls_for(
        &self,
        space_ext_id: &str,
    ) -> Vec<(i64, i64, HistoryOrder, Option<String>)> {
        self.history_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(s, _, _, _, _)| s == space_ext_id)
            .map(|(_, f, t, ord, p)| (*f, *t, *ord, p.clone()))
            .collect()
    }

    async fn wait_for_no_active_history_calls(&self, desc: &str) {
        let deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
        loop {
            let wait = self.history_call_exited.notified();
            tokio::pin!(wait);
            wait.as_mut().enable();
            if self.active_history_calls.load(Ordering::SeqCst) == 0 {
                return;
            }
            tokio::time::timeout_at(deadline, wait)
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for: {desc}"));
        }
    }
}

#[async_trait]
impl ChannelDriver for HistoryTestDriver {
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
        if let Some(err) = self.subscribe_errors.lock().unwrap().pop_front() {
            return Err(err);
        }
        self.inner.subscribe(req).await
    }
    async fn ack(&self, req: AckBatchReq) -> Result<(), ChannelError> {
        let res = self.inner.ack(req.clone()).await;
        if res.is_ok() {
            self.acked_seqs.lock().unwrap().push(req.seq);
        }
        res
    }
    async fn get_space(&self, space_id: &RemoteSpaceId) -> Result<SpaceMetadata, ChannelError> {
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
        struct ActiveGuard<'a>(&'a AtomicUsize, &'a Notify);
        impl Drop for ActiveGuard<'_> {
            fn drop(&mut self) {
                if self.0.fetch_sub(1, Ordering::SeqCst) == 1 {
                    self.1.notify_waiters();
                }
            }
        }
        let now_active = self.active_history_calls.fetch_add(1, Ordering::SeqCst) + 1;
        let _active_guard = ActiveGuard(&self.active_history_calls, &self.history_call_exited);
        let mut prev_max = self.max_concurrent_history_calls.load(Ordering::SeqCst);
        while now_active > prev_max {
            match self.max_concurrent_history_calls.compare_exchange_weak(
                prev_max,
                now_active,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(cur) => prev_max = cur,
            }
        }

        self.history_calls.lock().unwrap().push((
            req.space_id.as_str().to_owned(),
            req.from_ms.as_i64(),
            req.to_ms.as_i64(),
            req.order,
            req.page_token.clone(),
        ));
        let gate = self.mid_rpc_gate.lock().unwrap().take();
        if let Some((entered, proceed)) = gate {
            let wait = proceed.notified();
            tokio::pin!(wait);
            wait.as_mut().enable();
            entered.notify_one();
            wait.await;
        }
        let delay = *self.history_delay.lock().unwrap();
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        let fail_err = self
            .fail_spaces
            .lock()
            .unwrap()
            .get(req.space_id.as_str())
            .cloned();
        if let Some(err) = fail_err {
            return Err(err);
        }
        let ignore_from = self
            .unfiltered_spaces
            .lock()
            .unwrap()
            .contains(req.space_id.as_str());
        let dup_token = self
            .duplicate_token_spaces
            .lock()
            .unwrap()
            .contains(req.space_id.as_str());
        let custom_page = {
            let custom = self.custom_history.lock().unwrap();
            custom.get(req.space_id.as_str()).map(|all| {
                let mut filtered: Vec<MessageCreatedEvent> = all
                    .iter()
                    .filter(|m| {
                        (ignore_from || m.created_at >= req.from_ms) && m.created_at < req.to_ms
                    })
                    .cloned()
                    .collect();
                filtered.sort_by_key(|m| m.created_at);
                if req.order == HistoryOrder::Desc {
                    filtered.reverse();
                }
                let offset = req
                    .page_token
                    .as_deref()
                    .and_then(|t| t.strip_prefix("off:"))
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(0);
                let lim = req.limit.max(1) as usize;
                let end = offset.saturating_add(lim).min(filtered.len());
                let page_msgs = if offset < filtered.len() {
                    filtered[offset..end].to_vec()
                } else {
                    Vec::new()
                };
                let next_page_token = if dup_token {
                    Some("stuck_dup_tok".to_owned())
                } else {
                    (end < filtered.len()).then(|| format!("off:{end}"))
                };
                HistoryPage {
                    messages: page_msgs,
                    next_page_token,
                    complete: true,
                }
            })
        };
        if let Some(page) = custom_page {
            return Ok(page);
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
    core: Arc<FakeCore>,
    thread: Arc<RecordingThread>,
    con: String,
}

fn setup() -> Harness {
    let core = Arc::new(FakeCore::default());
    let flow_setup = FlowSetup::new(core.clone());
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
    let thread = Arc::new(RecordingThread::default());
    let ch = Channels::builder(env.modules.clone(), conns, Arc::new(flow))
        .adapter(fake)
        .thread(thread.clone())
        .build();
    let (con, _bot_acc) =
        FakeChannel::seed_connection(env.store(), &caller(WS, ME), None).expect("connection");
    Harness {
        env,
        _keys: keys,
        ch,
        core,
        thread,
        con,
    }
}

fn make_remote_msg(space_ext: &str, msg_ext: &str, text: &str, at_ms: i64) -> MessageCreatedEvent {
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

#[allow(clippy::too_many_arguments)]
fn seed_space(
    store: &Store,
    ws: &str,
    con: &str,
    space_id: &str,
    kind: &str,
    ext_id: &str,
    name: &str,
    last_message_at: Option<i64>,
) {
    steve_store::testkit::channels::seed_space_with_identity(
        store,
        space_id,
        ws,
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
    if let Some(at) = last_message_at {
        store
            .write(|w| steve_store::channel_spaces::touch(w, space_id, at, false))
            .expect("touch last_message");
    }
}

fn all_messages_in_space(store: &Store, space_id: &str) -> Vec<messages::ChanMessage> {
    let mut all = Vec::new();
    let mut cursor: Option<(i64, String)> = None;
    loop {
        let batch = messages::page_before(
            store,
            space_id,
            ME,
            cursor.as_ref().map(|(ts, id)| (*ts, id.as_str())),
            100,
        )
        .unwrap();
        if batch.is_empty() {
            break;
        }
        cursor = batch.last().map(|m| (m.created, m.id.clone()));
        all.extend(batch);
    }
    all
}

fn count_messages_in_space(store: &Store, space_id: &str) -> i64 {
    all_messages_in_space(store, space_id).len() as i64
}

fn count_non_history_messages_in_space(store: &Store, space_id: &str) -> i64 {
    all_messages_in_space(store, space_id)
        .into_iter()
        .filter(|m| m.history.is_none())
        .count() as i64
}

fn total_chan_messages(store: &Store) -> i64 {
    steve_store::channel_message_repo::fixtures::total_messages(store).unwrap()
}

const TEST_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
/// Generous wall-clock deadline for multi-space background recovery waits under heavy CPU load.
const RECOVERY_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
const TEST_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(20);

fn has_space_event(events: &[BusEvent], space_id: &str) -> bool {
    events.iter().any(|e| {
        matches!(
            e,
            BusEvent::Domain(steve_types::DomainEvent::Channels(
                ChannelsEvent::Space {
                    ws,
                    id,
                    kind: steve_types::SpaceEventKind::Data,
                }
            )) if ws.as_str() == WS && id.as_str() == space_id
        )
    })
}

async fn wait_for_space_event(env: &TestEnv, space_id: &str) {
    let deadline = Instant::now() + TEST_WAIT_TIMEOUT;
    loop {
        if has_space_event(&env.take_events(), space_id) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for ChannelsEvent::Space {{ ws: {WS}, id: {space_id} }}"
        );
        tokio::time::sleep(TEST_WAIT_POLL_INTERVAL).await;
    }
}

async fn wait_until<F>(desc: &str, mut pred: F)
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + TEST_WAIT_TIMEOUT;
    loop {
        if pred() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for: {desc}");
        tokio::time::sleep(TEST_WAIT_POLL_INTERVAL).await;
    }
}

async fn wait_until_ready<F>(timeout: Duration, desc: &str, mut check: F)
where
    F: FnMut() -> Result<(), String>,
{
    let started = Instant::now();
    let deadline = started + timeout;
    loop {
        match check() {
            Ok(()) => return,
            Err(status) => {
                assert!(
                    Instant::now() < deadline,
                    "timed out after {:?} waiting for {desc}: {status}",
                    started.elapsed()
                );
            }
        }
        tokio::time::sleep(TEST_WAIT_POLL_INTERVAL).await;
    }
}

async fn wait_for_recovery_and_baseline(
    store: &Store,
    con: &str,
    expected_total: usize,
    expected_baseline_updated: i64,
    desc: &str,
) {
    wait_until_ready(RECOVERY_WAIT_TIMEOUT, desc, || {
        let got_msgs = total_chan_messages(store) as usize;
        let got_baseline = store
            .read(|r| channel_positions::external_cursor(r, con, V2_CURSOR_CONTAINER))
            .unwrap()
            .map(|c| c.updated);
        let msgs_done = got_msgs >= expected_total;
        let baseline_done = got_baseline == Some(expected_baseline_updated);
        match (msgs_done, baseline_done) {
            (true, true) => Ok(()),
            (false, false) => Err(format!(
                "messages not reached ({got_msgs}/{expected_total}) and baseline not committed (got={got_baseline:?}, want=Some({expected_baseline_updated}))"
            )),
            (false, true) => Err(format!(
                "messages not reached ({got_msgs}/{expected_total}; baseline committed at {expected_baseline_updated})"
            )),
            (true, false) => Err(format!(
                "baseline not committed (got={got_baseline:?}, want=Some({expected_baseline_updated}); messages={got_msgs}/{expected_total})"
            )),
        }
    })
    .await;
}

async fn api_call(
    app: &Router,
    ws: &str,
    me: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let mut builder = Request::builder().method(method).uri(path);
    let bytes = match body {
        Some(v) => {
            builder = builder.header("content-type", "application/json");
            serde_json::to_vec(&v).unwrap()
        }
        None => Vec::new(),
    };
    let mut req = builder.body(Body::from(bytes)).unwrap();
    req.extensions_mut().insert(caller(ws, me));
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let raw = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let parsed = if raw.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&raw)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&raw).into_owned()))
    };
    (status, parsed)
}

#[tokio::test(flavor = "multi_thread")]
async fn cursor_reset_recovers_all_36_mixed_oc_and_numeric_spaces_after_90m_outage() {
    let h = setup();
    let t_now = h.env.clock.now();
    let t_cursor = t_now - 90 * 60_000;

    // Seed an expired cursor persisted 90 minutes ago before the outage.
    let expired_token = "cur_expired_90m";
    h.env
        .store()
        .write(|w| {
            channel_positions::save_external_token(
                w,
                WS,
                &h.con,
                V2_CURSOR_CONTAINER,
                expired_token,
                t_cursor,
            )
        })
        .unwrap();

    let drv = Arc::new(HistoryTestDriver::new(CapabilityProfile::DelegatedUser));
    drv.inner
        .mark_cursor_too_old(SyncCursor::from(expired_token));

    // Production-shaped mix (>20 spaces): 18 oc_ groups + 8 oc_ channels + 10 19-digit DMs = 36.
    let mut expected_counts: BTreeMap<String, usize> = BTreeMap::new();
    for idx in 0..36usize {
        let (space_id, kind, ext_id, name) = if idx < 18 {
            (
                format!("spc_grp_{idx:02}"),
                "group",
                format!("oc_group_prod_{idx:02}"),
                format!("Group {idx}"),
            )
        } else if idx < 26 {
            let c_idx = idx - 18;
            (
                format!("spc_chan_{c_idx:02}"),
                "channel",
                format!("oc_topic_prod_{c_idx:02}"),
                format!("Topic {c_idx}"),
            )
        } else {
            let d_idx = idx - 26;
            (
                format!("spc_dm_{d_idx:02}"),
                "dm",
                format!("73000000000000000{d_idx:02}"),
                format!("DM {d_idx}"),
            )
        };
        // Rank order descending by last_message so ranks 20..35 sit beyond the old 20-space cap.
        let last_seen = t_cursor - (idx as i64) * 10_000;
        seed_space(
            h.env.store(),
            WS,
            &h.con,
            &space_id,
            kind,
            &ext_id,
            &name,
            Some(last_seen),
        );
        drv.inner.upsert_space(
            SpaceMetadata {
                space_id: RemoteSpaceId::from(ext_id.as_str()),
                kind: match kind {
                    "dm" => V2SpaceKind::Direct,
                    "channel" => V2SpaceKind::Channel,
                    _ => V2SpaceKind::Group,
                },
                name: name.clone(),
                topic: None,
                avatar_url: None,
                avatar_asset_id: None,
                member_count: Some(4),
                human_member_count: Some(4),
                bot_member_count: Some(0),
                external_boundary: ExternalBoundary::InternalOnly,
                shared_space_key: None,
                archived: false,
                native_url: None,
            },
            Vec::new(),
            true,
        );

        // Include multi-page volume (125 messages = 3 pages at page_limit 50) on busy space #25
        // (rank 26, strictly beyond old cap=20), and 3..5 msgs across the remaining 35 spaces.
        let msg_count = if idx == 25 { 125 } else { 3 + (idx % 3) };
        let mut msgs = Vec::with_capacity(msg_count);
        for m in 0..msg_count {
            let at = t_cursor + 60_000 + (m as i64) * 30_000;
            msgs.push(make_remote_msg(
                &ext_id,
                &format!("om_{idx:02}_{m:03}"),
                &format!("missed {idx}:{m}"),
                at,
            ));
        }
        drv.set_space_history(&ext_id, msgs);
        expected_counts.insert(space_id, msg_count);
    }
    let expected_total: usize = expected_counts.values().sum();
    assert!(
        expected_total > 200,
        "fixture must exceed 200 missed messages, got {expected_total}"
    );

    let cfg = V2SessionConfig {
        reconnect_base: Duration::from_millis(10),
        reconnect_max: Duration::from_millis(40),
        call_timeout: Duration::from_secs(5),
        gap_space_pacing: Duration::ZERO,
        ..V2SessionConfig::default()
    };
    let cancel = CancellationToken::new();
    let task = tokio::spawn(v2_session::run_v2_session(
        h.ch.clone(),
        WS.to_owned(),
        h.con.clone(),
        drv.clone(),
        cfg,
        cancel.clone(),
    ));

    // Wait until all 36 spaces recover AND `advance_external_baseline` commits `updated = t_now`.
    wait_for_recovery_and_baseline(
        h.env.store(),
        &h.con,
        expected_total,
        t_now,
        "36-space 90m cursor_reset recovery",
    )
    .await;
    cancel.cancel();
    task.await.unwrap().unwrap();

    for (space_id, want) in &expected_counts {
        assert_eq!(
            count_messages_in_space(h.env.store(), space_id) as usize,
            *want,
            "space {space_id} missed messages after 90m cursor_reset"
        );
        assert_eq!(
            count_non_history_messages_in_space(h.env.store(), space_id),
            0,
            "all recovered messages in {space_id} must carry non-null history marker"
        );
    }
    assert_eq!(total_chan_messages(h.env.store()) as usize, expected_total);
    assert_eq!(
        h.thread.said_count(),
        0,
        "backfill must never trigger thread automation"
    );
    assert!(
        h.core.calls().is_empty(),
        "backfill must never trigger steve-core runs: {:?}",
        h.core.calls()
    );

    // Expired cursor token is cleared to "", while baseline `updated` advanced to t_now.
    let after_cur = h
        .env
        .store()
        .read(|r| channel_positions::external_cursor(r, &h.con, V2_CURSOR_CONTAINER))
        .unwrap()
        .expect("cursor row remains");
    assert_eq!(after_cur.token.as_deref(), Some(""));
    assert_eq!(after_cur.updated, t_now);

    // Idempotency check: re-running same gap writes 0 duplicates.
    let drv_bound =
        h.ch.drivers()
            .register(&h.con, drv.clone(), drv.hello().await.unwrap());
    let again = v2_session::backfill_gap(
        &h.ch,
        WS,
        &h.con,
        &drv_bound,
        &steve_channel_api::StreamGapEvent {
            reason: steve_channel_api::StreamGapReason::CursorExpired,
            affected_spaces: steve_channel_api::GapScope::All,
            from_ms: TimestampMs::new(t_cursor - V2_CURSOR_RESET_OVERLAP_MS),
            to_ms: TimestampMs::new(t_now),
        },
        cfg,
    )
    .await;
    assert_eq!(again, 0);
    assert_eq!(total_chan_messages(h.env.store()) as usize, expected_total);
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_cursor_writes_null_token_baseline_and_recovers_on_subsequent_reconnect() {
    let h = setup();
    let t0 = h.env.clock.now();

    // Unit bounds for compute_cursor_reset_from_ms.
    assert_eq!(
        compute_cursor_reset_from_ms(Some(t0 - 90 * 60_000), t0),
        t0 - 90 * 60_000 - V2_CURSOR_RESET_OVERLAP_MS
    );
    assert_eq!(
        compute_cursor_reset_from_ms(Some(t0 - 10 * 86_400_000), t0),
        t0 - V2_CURSOR_RESET_MAX_LOOKBACK_MS
    );
    assert_eq!(
        compute_cursor_reset_from_ms(None, t0),
        t0 - V2_CURSOR_RESET_DEFAULT_LOOKBACK_MS
    );
    assert_eq!(
        compute_cursor_reset_from_ms(Some(t0 + 10_000), t0),
        t0 - V2_CURSOR_RESET_DEFAULT_LOOKBACK_MS
    );

    let drv = Arc::new(HistoryTestDriver::new(CapabilityProfile::DelegatedUser));
    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_base_oc",
        "group",
        "oc_base_grp",
        "Baseline Group",
        Some(t0 - 1_000),
    );
    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_base_dm",
        "dm",
        "7399999999999999001",
        "Baseline DM",
        Some(t0 - 2_000),
    );

    // 1. Fresh connection with no persisted cursor subscribes from Now and saves NULL-token baseline.
    let cancel1 = CancellationToken::new();
    let cfg = V2SessionConfig {
        reconnect_base: Duration::from_millis(10),
        reconnect_max: Duration::from_millis(30),
        call_timeout: Duration::from_secs(5),
        ..V2SessionConfig::default()
    };
    let task1 = tokio::spawn(v2_session::run_v2_session(
        h.ch.clone(),
        WS.to_owned(),
        h.con.clone(),
        drv.clone(),
        cfg,
        cancel1.clone(),
    ));
    for _ in 0..100 {
        if h.env
            .store()
            .read(|r| channel_positions::external_cursor(r, &h.con, V2_CURSOR_CONTAINER))
            .unwrap()
            .is_some()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    cancel1.cancel();
    task1.await.unwrap().unwrap();

    assert_eq!(
        h.env
            .store()
            .read(|r| channel_positions::external_token(r, &h.con, V2_CURSOR_CONTAINER))
            .unwrap(),
        None,
        "initial subscribe must keep external_token() == None"
    );
    assert_eq!(
        h.env
            .store()
            .read(|r| channel_positions::external_cursor(r, &h.con, V2_CURSOR_CONTAINER))
            .unwrap(),
        Some(ExternalCursor {
            token: None,
            updated: t0,
        })
    );

    // 2. Simulate 75-minute disconnect with missed messages across oc_ and numeric DM spaces.
    let t1 = h.env.clock.advance(75 * 60_000);
    drv.set_space_history(
        "oc_base_grp",
        vec![make_remote_msg(
            "oc_base_grp",
            "om_base_1",
            "during 75m outage grp",
            t0 + 40 * 60_000,
        )],
    );
    drv.set_space_history(
        "7399999999999999001",
        vec![make_remote_msg(
            "7399999999999999001",
            "om_base_2",
            "during 75m outage dm",
            t0 + 50 * 60_000,
        )],
    );

    // Failed fallback subscribe(Now) leaves baseline `updated = t0` untouched; next retry succeeds.
    drv.push_subscribe_error(ChannelError::simple(
        ChannelErrorCode::UpstreamUnavailable,
        RetryDirective::Backoff,
        ErrorScope::Connection,
    ));

    let cancel2 = CancellationToken::new();
    let task2 = tokio::spawn(v2_session::run_v2_session(
        h.ch.clone(),
        WS.to_owned(),
        h.con.clone(),
        drv.clone(),
        cfg,
        cancel2.clone(),
    ));
    // Wait until both missed messages recover AND `advance_external_baseline` commits `updated = t1`.
    wait_for_recovery_and_baseline(
        h.env.store(),
        &h.con,
        2,
        t1,
        "75m NULL-token baseline reconnect recovery",
    )
    .await;
    cancel2.cancel();
    task2.await.unwrap().unwrap();

    assert_eq!(count_messages_in_space(h.env.store(), "spc_base_oc"), 1);
    assert_eq!(count_messages_in_space(h.env.store(), "spc_base_dm"), 1);
    let after = h
        .env
        .store()
        .read(|r| channel_positions::external_cursor(r, &h.con, V2_CURSOR_CONTAINER))
        .unwrap()
        .unwrap();
    assert_eq!(after.updated, t1);
}

#[tokio::test(flavor = "multi_thread")]
async fn on_demand_sync_fetches_stale_and_empty_dedups_concurrent_and_respects_cooldown() {
    let h = setup();
    let drv = Arc::new(HistoryTestDriver::new(CapabilityProfile::DelegatedUser));
    v2_session::register_v2_driver(&h.ch, WS, &h.con, drv.clone(), Duration::from_secs(5))
        .await
        .unwrap();
    let viewer = Viewer::bare(WS, ME);
    let now = h.env.clock.now();

    // 1. Stale oc_ space (last_message = now - 10m, unreconciled).
    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_od_stale",
        "group",
        "oc_od_stale",
        "Stale Group",
        Some(now - 10 * 60_000),
    );
    drv.set_space_history(
        "oc_od_stale",
        vec![make_remote_msg(
            "oc_od_stale",
            "om_od_1",
            "fetched on open",
            now - 8 * 60_000,
        )],
    );

    // 2. Empty 19-digit DM (last_message = None, unreconciled).
    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_od_empty",
        "dm",
        "7388888888888888001",
        "Empty DM",
        None,
    );
    drv.set_space_history(
        "7388888888888888001",
        vec![make_remote_msg(
            "7388888888888888001",
            "om_od_dm_1",
            "missed dm",
            now - 2 * 60 * 60_000,
        )],
    );

    // 3. Space with very recent `last_message = now - 30s` but NO per-space reconciliation marker
    // yet must still reconcile once on open, then stay Fresh across in-memory tracker resets.
    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_od_fresh",
        "group",
        "oc_od_fresh",
        "Fresh Group",
        Some(now - 30_000),
    );
    drv.set_space_history("oc_od_fresh", Vec::new());
    assert_eq!(
        h.ch.sync_space_if_stale(&viewer, "spc_od_fresh").await,
        SpaceSyncOutcome::Synced {
            recovered: 0,
            duplicates: 0,
            status: SpaceBackfillStatus::Ok,
        }
    );
    assert_eq!(drv.history_calls_for("oc_od_fresh").len(), 1);
    assert_eq!(
        drv.history_calls_for("oc_od_fresh")[0].2,
        HistoryOrder::Desc
    );
    assert_eq!(
        h.env
            .store()
            .read(|r| channel_positions::space_reconciled_at(r, &h.con, "spc_od_fresh"))
            .unwrap(),
        Some(now)
    );
    // Simulate Hub restart (in-memory tracker wiped) + reopen 30s later (< 5m TTL): Fresh via SQLite!
    h.ch.history_sync().invalidate(WS, "spc_od_fresh");
    let t1 = h.env.clock.advance(30_000);
    assert_eq!(
        h.ch.sync_space_if_stale(&viewer, "spc_od_fresh").await,
        SpaceSyncOutcome::Fresh
    );
    assert_eq!(drv.history_calls_for("oc_od_fresh").len(), 1);

    let out_stale = h.ch.sync_space_if_stale(&viewer, "spc_od_stale").await;
    assert_eq!(
        out_stale,
        SpaceSyncOutcome::Synced {
            recovered: 1,
            duplicates: 0,
            status: SpaceBackfillStatus::Ok,
        }
    );
    assert_eq!(count_messages_in_space(h.env.store(), "spc_od_stale"), 1);
    assert_eq!(
        h.env
            .store()
            .read(|r| channel_positions::space_reconciled_at(r, &h.con, "spc_od_stale"))
            .unwrap(),
        Some(t1)
    );

    let out_empty = h.ch.sync_space_if_stale(&viewer, "spc_od_empty").await;
    assert_eq!(
        out_empty,
        SpaceSyncOutcome::Synced {
            recovered: 1,
            duplicates: 0,
            status: SpaceBackfillStatus::Ok,
        }
    );
    assert_eq!(count_messages_in_space(h.env.store(), "spc_od_empty"), 1);

    // Advance 60s (< 5m cooldown): repeated opens hit Cooldown with 0 RPC calls.
    h.env.clock.advance(60_000);
    assert_eq!(
        h.ch.sync_space_if_stale(&viewer, "spc_od_stale").await,
        SpaceSyncOutcome::Cooldown
    );
    assert_eq!(
        h.ch.sync_space_if_stale(&viewer, "spc_od_empty").await,
        SpaceSyncOutcome::Cooldown
    );
    assert_eq!(drv.history_calls_for("oc_od_stale").len(), 1);
    assert_eq!(drv.history_calls_for("7388888888888888001").len(), 1);

    // Advance +6m past TTL & add newer message: incremental Desc window uses reconciled `t1` - 60s.
    let later = h.env.clock.advance(6 * 60_000);
    drv.set_space_history(
        "oc_od_stale",
        vec![
            make_remote_msg(
                "oc_od_stale",
                "om_od_1",
                "fetched on open",
                now - 8 * 60_000,
            ),
            make_remote_msg("oc_od_stale", "om_od_2", "newer after ttl", later - 10_000),
        ],
    );
    // Space already has 1 local row (`om_od_1`), so 5 concurrent opens return StartedInBackground
    // (or Cooldown once finished) without waiting, while coalescing into 1 background RPC.
    let _ = h.env.take_events();
    *drv.history_delay.lock().unwrap() = Some(Duration::from_millis(80));
    let (r1, r2, r3, r4, r5) = tokio::join!(
        h.ch.sync_space_if_stale(&viewer, "spc_od_stale"),
        h.ch.sync_space_if_stale(&viewer, "spc_od_stale"),
        h.ch.sync_space_if_stale(&viewer, "spc_od_stale"),
        h.ch.sync_space_if_stale(&viewer, "spc_od_stale"),
        h.ch.sync_space_if_stale(&viewer, "spc_od_stale"),
    );
    *drv.history_delay.lock().unwrap() = None;
    let results = [r1, r2, r3, r4, r5];
    assert!(
        results
            .iter()
            .any(|r| matches!(r, SpaceSyncOutcome::StartedInBackground)),
        "expected populated concurrent opens to return StartedInBackground: {results:?}"
    );
    assert!(
        results.iter().all(|r| matches!(
            r,
            SpaceSyncOutcome::StartedInBackground | SpaceSyncOutcome::Cooldown
        )),
        "unexpected outcomes for populated space: {results:?}"
    );
    wait_for_space_event(&h.env, "spc_od_stale").await;
    let calls = drv.history_calls_for("oc_od_stale");
    assert_eq!(calls.len(), 2, "5 concurrent opens must issue only 1 RPC");
    assert_eq!(calls[1].0, t1 - 60_000);
    assert_eq!(calls[1].1, later);
    assert_eq!(calls[1].2, HistoryOrder::Desc);
    assert_eq!(count_messages_in_space(h.env.store(), "spc_od_stale"), 2);
    assert_eq!(
        h.env
            .store()
            .read(|r| channel_positions::space_reconciled_at(r, &h.con, "spc_od_stale"))
            .unwrap(),
        Some(later)
    );

    // Out-of-lock generation mismatch check: invalidate() mid-flight rejects stale writeback
    // (both in-memory cooldown and durable SQLite reconciliation timestamp).
    let entered = Arc::new(Notify::new());
    let proceed = Arc::new(Notify::new());
    *drv.mid_rpc_gate.lock().unwrap() = Some((entered.clone(), proceed.clone()));
    let t_superseded = h.env.clock.advance(6 * 60_000);
    let ch_clone = h.ch.clone();
    let v_clone = viewer.clone();
    let fut = tokio::spawn(async move {
        ch_clone
            .sync_space_if_stale_with_config(
                &v_clone,
                "spc_od_stale",
                SpaceHistorySyncConfig::default(),
            )
            .await
    });
    assert_eq!(fut.await.unwrap(), SpaceSyncOutcome::StartedInBackground);
    entered.notified().await;
    h.ch.history_sync().invalidate(WS, "spc_od_stale");
    proceed.notify_one();
    drv.wait_for_no_active_history_calls("superseded list_history RPC exits")
        .await;
    // Allow post-RPC generation check to run before probing the store/slot.
    tokio::time::sleep(Duration::from_millis(30)).await;
    // Since the superseded worker's writeback was rejected, neither cooldown nor `later` advanced.
    assert_eq!(
        h.env
            .store()
            .read(|r| channel_positions::space_reconciled_at(r, &h.con, "spc_od_stale"))
            .unwrap(),
        Some(later)
    );
    let calls_before = drv.history_calls_for("oc_od_stale").len();
    let next_out = h.ch.sync_space_if_stale(&viewer, "spc_od_stale").await;
    assert_eq!(
        next_out,
        SpaceSyncOutcome::StartedInBackground,
        "expected fresh background sync after invalidate(), got {next_out:?}"
    );
    wait_until(
        "post-invalidate background sync persists reconciled_at",
        || {
            drv.history_calls_for("oc_od_stale").len() == calls_before + 1
                && h.env
                    .store()
                    .read(|r| channel_positions::space_reconciled_at(r, &h.con, "spc_od_stale"))
                    .unwrap()
                    == Some(t_superseded)
        },
    )
    .await;
    assert_eq!(h.thread.said_count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn on_demand_sync_timeout_continues_in_background_and_emits_space_event() {
    let h = setup();
    let drv = Arc::new(HistoryTestDriver::new(CapabilityProfile::DelegatedUser));
    let entered = Arc::new(Notify::new());
    let proceed = Arc::new(Notify::new());
    *drv.mid_rpc_gate.lock().unwrap() = Some((entered.clone(), proceed.clone()));
    *drv.history_delay.lock().unwrap() = Some(Duration::from_millis(60));
    v2_session::register_v2_driver(&h.ch, WS, &h.con, drv.clone(), Duration::from_secs(5))
        .await
        .unwrap();

    let now = h.env.clock.now();
    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_od_slow",
        "group",
        "oc_od_slow",
        "Slow Group",
        Some(now - 20 * 60_000),
    );
    drv.set_space_history(
        "oc_od_slow",
        vec![
            make_remote_msg(
                "oc_od_slow",
                "om_slow_1",
                "slow history reply 1",
                now - 5 * 60_000,
            ),
            make_remote_msg(
                "oc_od_slow",
                "om_slow_2",
                "slow history reply 2",
                now - 4 * 60_000,
            ),
        ],
    );
    let _ = h.env.take_events();

    let viewer = Viewer::bare(WS, ME);
    let outcome =
        h.ch.sync_space_if_stale_with_config(
            &viewer,
            "spc_od_slow",
            SpaceHistorySyncConfig {
                open_wait: Duration::from_millis(30),
                ..SpaceHistorySyncConfig::default()
            },
        )
        .await;
    assert_eq!(outcome, SpaceSyncOutcome::TimedOutInBackground);

    // Wait while background task is held at `mid_rpc_gate`, then release it; zero premature Space
    // events may fire while ingesting backfill messages before `slot.in_flight` & cooldown commit.
    entered.notified().await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let premature = h.env.take_events().into_iter().any(|e| {
        matches!(
            e,
            BusEvent::Domain(steve_types::DomainEvent::Channels(
                ChannelsEvent::Space { ws, id, .. }
            )) if ws.as_str() == WS && id.as_str() == "spc_od_slow"
        )
    });
    assert!(
        !premature,
        "backfill ingestion must not emit premature ChannelsEvent::Space before tracker commit"
    );
    proceed.notify_one();

    // Wait for background task to complete and emit ChannelsEvent::Space { ws, id: "spc_od_slow" }.
    let mut seen_events = 0usize;
    wait_until_ready(
        RECOVERY_WAIT_TIMEOUT,
        "background completion ChannelsEvent::Space for spc_od_slow",
        || {
            let evs = h.env.take_events();
            seen_events += evs.len();
            if has_space_event(&evs, "spc_od_slow") {
                return Ok(());
            }
            let msgs = count_messages_in_space(h.env.store(), "spc_od_slow");
            let reconciled = h
                .env
                .store()
                .read(|r| channel_positions::space_reconciled_at(r, &h.con, "spc_od_slow"))
                .unwrap();
            Err(format!(
                "ChannelsEvent::Space not emitted yet (seen_events={seen_events}, msgs={msgs}/2, reconciled_at={reconciled:?})"
            ))
        },
    )
    .await;
    assert_eq!(count_messages_in_space(h.env.store(), "spc_od_slow"), 2);
    assert!(
        h.env
            .store()
            .read(|r| channel_positions::space_reconciled_at(r, &h.con, "spc_od_slow"))
            .unwrap()
            .is_some(),
        "reconciled timestamp must already be persisted when completion Space event fires"
    );

    // Reload triggered by SSE event immediately sees Cooldown (0 extra RPCs).
    assert_eq!(
        h.ch.sync_space_if_stale(&viewer, "spc_od_slow").await,
        SpaceSyncOutcome::Cooldown
    );
    assert_eq!(drv.history_calls_for("oc_od_slow").len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn manual_backfill_endpoint_enforces_owner_only_bounds_audit_and_partial_failure() {
    let h = setup();
    let app = channels_api::routes(h.ch.clone()).with_state(h.env.modules.clone());
    let now = h.env.clock.now();
    let from_ms = now - 2 * 60 * 60_000;
    let to_ms = now;

    // Additional workspace owner & other member & private connection for fail-closed auth checks.
    let (con_other_personal, _) =
        FakeChannel::seed_connection(h.env.store(), &caller(WS, OTHER), Some("other_user_handle"))
            .unwrap();
    let (con_other_con, _) =
        FakeChannel::seed_bot_connection(h.env.store(), &caller(WS, ME), "bot_b", "Bot B").unwrap();

    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_bf_ok",
        "group",
        "oc_bf_ok",
        "BF OK",
        Some(from_ms - 10_000),
    );
    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_bf_dm",
        "dm",
        "7377777777777777001",
        "BF DM",
        Some(from_ms - 10_000),
    );
    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_bf_trunc",
        "group",
        "oc_bf_trunc",
        "BF Trunc",
        Some(from_ms - 10_000),
    );
    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_bf_fail",
        "group",
        "oc_bf_fail",
        "BF Fail",
        Some(from_ms - 10_000),
    );
    seed_space(
        h.env.store(),
        WS,
        &con_other_con,
        "spc_other_con",
        "group",
        "oc_other_con",
        "Other Con Space",
        None,
    );

    let drv = Arc::new(HistoryTestDriver::new(CapabilityProfile::DelegatedUser));
    drv.set_space_history(
        "oc_bf_ok",
        vec![
            make_remote_msg("oc_bf_ok", "om_bf_1", "bf ok 1", from_ms + 1_000),
            make_remote_msg("oc_bf_ok", "om_bf_2", "bf ok 2", from_ms + 2_000),
        ],
    );
    drv.set_space_history(
        "7377777777777777001",
        vec![make_remote_msg(
            "7377777777777777001",
            "om_bf_dm_1",
            "bf dm 1",
            from_ms + 3_000,
        )],
    );
    // 110 messages at page_limit=50 with max_pages=2 recovers 100 and leaves status=truncated.
    let trunc_msgs: Vec<_> = (0..110usize)
        .map(|i| {
            make_remote_msg(
                "oc_bf_trunc",
                &format!("om_trunc_{i:03}"),
                &format!("t{i}"),
                from_ms + 1_000 + (i as i64) * 100,
            )
        })
        .collect();
    drv.set_space_history("oc_bf_trunc", trunc_msgs);
    drv.fail_space_history(
        "oc_bf_fail",
        ChannelError::simple(
            ChannelErrorCode::UpstreamUnavailable,
            RetryDirective::Backoff,
            ErrorScope::TargetSpace,
        ),
    );

    let url = format!("/channels/connections/{}/backfill", h.con);

    // 1. Offline connection -> 409 Conflict before RPC.
    let valid_body = json!({
        "space_ids": ["spc_bf_ok", "spc_bf_dm"],
        "from_ms": from_ms,
        "to_ms": to_ms,
    });
    let (st, _) = api_call(&app, WS, ME, "POST", &url, Some(valid_body.clone())).await;
    assert_eq!(st, 409, "offline connection must return 409 Conflict");

    v2_session::register_v2_driver(&h.ch, WS, &h.con, drv.clone(), Duration::from_secs(5))
        .await
        .unwrap();

    // 2. Authorization checks: member, service principal, cross-workspace, other's personal con.
    let (st, _) = api_call(&app, WS, OTHER, "POST", &url, Some(valid_body.clone())).await;
    assert_eq!(st, 403, "workspace member must get 403");
    let (st, _) = api_call(
        &app,
        WS,
        "svc:worker",
        "POST",
        &url,
        Some(valid_body.clone()),
    )
    .await;
    assert_eq!(st, 403, "service principal must get 403");
    let (st, _) = api_call(&app, WS2, ME, "POST", &url, Some(valid_body.clone())).await;
    assert_eq!(st, 404, "cross-workspace owner must get 404");
    let (st, _) = api_call(
        &app,
        WS,
        ME,
        "POST",
        &format!("/channels/connections/{con_other_personal}/backfill"),
        Some(json!({"space_ids": ["spc_bf_ok"], "from_ms": from_ms, "to_ms": to_ms})),
    )
    .await;
    assert_eq!(st, 404, "another user's personal connection must get 404");

    // 3. Structural validation checks (all fail before any list_history call).
    let too_many: Vec<String> = (0..=BACKFILL_MAX_SPACES)
        .map(|i| format!("spc_{i}"))
        .collect();
    let bad_payloads = [
        json!({"space_ids": [], "from_ms": from_ms, "to_ms": to_ms}),
        json!({"space_ids": too_many, "from_ms": from_ms, "to_ms": to_ms}),
        json!({"space_ids": ["spc_bf_ok"], "from_ms": -1, "to_ms": to_ms}),
        json!({"space_ids": ["spc_bf_ok"], "from_ms": to_ms, "to_ms": to_ms}),
        json!({"space_ids": ["spc_bf_ok"], "from_ms": to_ms - BACKFILL_MAX_RANGE_MS - 1, "to_ms": to_ms}),
        json!({"space_ids": ["spc_bf_ok"], "from_ms": from_ms, "to_ms": to_ms, "max_pages": 0}),
        json!({"space_ids": ["spc_bf_ok"], "from_ms": from_ms, "to_ms": to_ms, "max_pages": BACKFILL_MAX_PAGES + 1}),
        json!({"space_ids": ["spc_other_con"], "from_ms": from_ms, "to_ms": to_ms}),
        json!({"space_ids": ["spc_does_not_exist"], "from_ms": from_ms, "to_ms": to_ms}),
        json!({"space_ids": ["spc_bf_ok"], "from_ms": from_ms, "to_ms": to_ms, "unexpected": true}),
    ];
    for body in bad_payloads {
        let (st, resp) = api_call(&app, WS, ME, "POST", &url, Some(body)).await;
        assert!(
            matches!(st, 400 | 404 | 422),
            "expected 4xx on invalid request, got {st}: {resp}"
        );
    }
    assert!(
        drv.history_calls().is_empty(),
        "rejected requests must never invoke list_history"
    );

    // 4. Historical backfill far in the past (> stale_ttl ago) must NOT suppress on-demand recent sync.
    let hist_to = now - 2 * 60 * 60_000;
    let hist_from = hist_to - 60_000;
    let (st, _) = api_call(
        &app,
        WS,
        ME,
        "POST",
        &url,
        Some(json!({
            "space_ids": ["spc_bf_ok"],
            "from_ms": hist_from,
            "to_ms": hist_to,
        })),
    )
    .await;
    assert_eq!(st, 200);
    assert!(
        matches!(
            h.ch.sync_space_if_stale(&Viewer::bare(WS, ME), "spc_bf_ok")
                .await,
            SpaceSyncOutcome::Synced { .. }
        ),
        "historical manual backfill must not put recent window into cooldown"
    );
    h.ch.history_sync().invalidate(WS, "spc_bf_ok");
    drv.set_space_history(
        "oc_bf_ok",
        vec![
            make_remote_msg("oc_bf_ok", "om_bf_1", "bf ok 1", from_ms + 1_000),
            make_remote_msg("oc_bf_ok", "om_bf_2", "bf ok 2", from_ms + 2_000),
            make_remote_msg("oc_bf_ok", "om_bf_3", "bf ok 3", from_ms + 2_500),
        ],
    );

    // 5. Recent backfill across mixed oc_ + 19-digit DM + truncated + failed spaces.
    let _ = h.env.take_events();
    let (st, body) = api_call(
        &app,
        WS,
        ME,
        "POST",
        &url,
        Some(json!({
            "space_ids": ["spc_bf_ok", "spc_bf_dm", "spc_bf_trunc", "spc_bf_fail", "spc_bf_ok"],
            "from_ms": from_ms,
            "to_ms": to_ms,
            "max_pages": 2,
        })),
    )
    .await;
    assert_eq!(st, 200, "manual backfill failed: {body}");
    assert_eq!(body["total_spaces"], 4);
    assert_eq!(body["succeeded_spaces"], 2);
    assert_eq!(body["truncated_spaces"], 1);
    assert_eq!(body["failed_spaces"], 1);
    assert_eq!(body["recovered"], 102);
    assert_eq!(body["duplicates"], 2);

    // Recent manual backfill places succeeded `spc_bf_ok` / `spc_bf_dm` into cooldown,
    // without marking an unreconciled narrow manual backfill (`spc_bf_dm`) as full-reconciled.
    assert_eq!(
        h.ch.sync_space_if_stale(&Viewer::bare(WS, ME), "spc_bf_ok")
            .await,
        SpaceSyncOutcome::Cooldown
    );
    assert_eq!(
        h.ch.sync_space_if_stale(&Viewer::bare(WS, ME), "spc_bf_dm")
            .await,
        SpaceSyncOutcome::Cooldown
    );
    assert_eq!(
        h.env
            .store()
            .read(|r| channel_positions::space_reconciled_at(r, &h.con, "spc_bf_dm"))
            .unwrap(),
        None
    );

    // Durable audit log written with incomplete_spaces trace (`audit_page` returns newest first).
    let audit_entries: Vec<_> = h
        .env
        .store()
        .audit_page(WS, ME, None, 50)
        .unwrap()
        .entries
        .into_iter()
        .filter(|e| e.action == "channel.backfill")
        .collect();
    assert_eq!(audit_entries.len(), 2);
    let latest_audit = &audit_entries[0];
    assert_eq!(latest_audit.actor, ME);
    assert_eq!(latest_audit.target, h.con);
    assert_eq!(latest_audit.detail["succeeded_spaces"], 2);
    assert_eq!(latest_audit.detail["truncated_spaces"], 1);
    assert_eq!(latest_audit.detail["failed_spaces"], 1);
    assert_eq!(
        latest_audit.detail["incomplete_spaces"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // ChannelsEvent::Space emitted with SpaceEventKind::Data for spaces that recovered messages.
    let evs = h.env.take_events();
    let space_ev_ids: Vec<(&str, steve_types::SpaceEventKind)> = evs
        .iter()
        .filter_map(|e| match e {
            BusEvent::Domain(steve_types::DomainEvent::Channels(ChannelsEvent::Space {
                id,
                kind,
                ..
            })) => Some((id.as_str(), *kind)),
            _ => None,
        })
        .collect();
    assert!(space_ev_ids.contains(&("spc_bf_ok", steve_types::SpaceEventKind::Data)));
    assert!(space_ev_ids.contains(&("spc_bf_dm", steve_types::SpaceEventKind::Data)));
    assert!(space_ev_ids.contains(&("spc_bf_trunc", steve_types::SpaceEventKind::Data)));
    assert!(!space_ev_ids.iter().any(|(id, _)| *id == "spc_bf_fail"));
    assert_eq!(h.thread.said_count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn on_demand_sync_fills_middle_gap_between_t0_and_t2_despite_recent_live_messages() {
    use steve_channel_api::{InboundEnvelope, InboundEvent};
    use steve_channels::inbound_v2::{self, InboundV2Outcome};

    let h = setup();
    let drv = Arc::new(HistoryTestDriver::new(CapabilityProfile::DelegatedUser));
    v2_session::register_v2_driver(&h.ch, WS, &h.con, drv.clone(), Duration::from_secs(5))
        .await
        .unwrap();
    let bound = h.ch.drivers().get(&h.con).expect("bound driver");
    let viewer = Viewer::bare(WS, ME);
    let now = h.env.clock.now();

    let ingest_live = |msg: MessageCreatedEvent| {
        let ch = h.ch.clone();
        let b = bound.clone();
        async move {
            let msg_ext = msg
                .locator
                .platform_id
                .as_ref()
                .expect("platform id")
                .as_str()
                .to_owned();
            let env = InboundEnvelope {
                event_id: EventId::new(format!("live:{msg_ext}")),
                cursor: None,
                occurred_at: msg.created_at,
                time_precision_ms: 1000,
                received_at: msg.created_at,
                payload: InboundEvent::MessageCreated(msg),
            };
            let out = inbound_v2::handle_envelope(&ch, WS, &b, env).await.unwrap();
            assert!(
                matches!(
                    out,
                    InboundV2Outcome::StoredMessage {
                        duplicate: false,
                        ..
                    }
                ),
                "unexpected live ingest outcome: {out:?}"
            );
        }
    };

    // Subcase A: unreconciled oc_ group with local messages < T0 AND 55 live messages > T2
    // (page 1 in Desc order is 100% duplicates, and spaces.last_message = now - 30s), while
    // [T0..T2] has 30 missing messages locally.
    let oc_ext = "oc_gap_prod_01";
    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_gap_oc",
        "group",
        oc_ext,
        "Gap Prod Group",
        None,
    );
    let mut oc_remote = Vec::new();
    for i in 0..5usize {
        let msg = make_remote_msg(
            oc_ext,
            &format!("om_pre_{i:02}"),
            &format!("before T0 #{i}"),
            now - 4 * 60 * 60_000 + (i as i64) * 60_000,
        );
        oc_remote.push(msg.clone());
        ingest_live(msg).await;
    }
    for i in 0..30usize {
        oc_remote.push(make_remote_msg(
            oc_ext,
            &format!("om_gap_{i:02}"),
            &format!("hole T0..T2 #{i}"),
            now - 160 * 60_000 + (i as i64) * 4 * 60_000,
        ));
    }
    for i in 0..55usize {
        let ts = now - 5 * 60_000 + (i as i64) * 5_000;
        let msg = make_remote_msg(
            oc_ext,
            &format!("om_live_{i:02}"),
            &format!("after T2 #{i}"),
            ts,
        );
        oc_remote.push(msg.clone());
        ingest_live(msg).await;
    }
    drv.set_space_history(oc_ext, oc_remote.clone());

    assert_eq!(count_messages_in_space(h.env.store(), "spc_gap_oc"), 60);
    assert_eq!(
        h.env
            .store()
            .read(|r| {
                Ok::<_, StoreError>((
                    channel_positions::space_reconciled_at(r, &h.con, "spc_gap_oc")?,
                    steve_store::channel_spaces::rows::get_in_workspace(r, WS, "spc_gap_oc")?
                        .and_then(|s| s.last_message),
                ))
            })
            .unwrap(),
        (None, Some(now))
    );

    let non_history_before = count_non_history_messages_in_space(h.env.store(), "spc_gap_oc");
    assert_eq!(non_history_before, 55);
    let said_before = h.thread.said_count();
    let core_before = h.core.calls().len();
    let _ = h.env.take_events();
    let out_oc = h.ch.sync_space_if_stale(&viewer, "spc_gap_oc").await;
    assert_eq!(out_oc, SpaceSyncOutcome::StartedInBackground);
    wait_for_space_event(&h.env, "spc_gap_oc").await;
    let oc_calls = drv.history_calls_for(oc_ext);
    assert_eq!(
        oc_calls.len(),
        2,
        "must walk backwards past duplicate page 1"
    );
    assert!(oc_calls.iter().all(|c| c.2 == HistoryOrder::Desc));
    let oc_msgs = all_messages_in_space(h.env.store(), "spc_gap_oc");
    assert_eq!(oc_msgs.len(), 90);
    let recovered_gap_msgs: Vec<_> = oc_msgs
        .iter()
        .filter(|m| {
            m.text
                .as_deref()
                .is_some_and(|t| t.starts_with("hole T0..T2 #"))
        })
        .collect();
    assert_eq!(recovered_gap_msgs.len(), 30);
    assert!(recovered_gap_msgs.iter().all(|m| m.history.is_some()));
    assert_eq!(
        count_non_history_messages_in_space(h.env.store(), "spc_gap_oc"),
        non_history_before
    );
    assert_eq!(
        h.env
            .store()
            .read(|r| steve_store::channel_spaces::rows::get_in_workspace(r, WS, "spc_gap_oc"))
            .unwrap()
            .and_then(|s| s.last_message),
        Some(now),
        "last_message must not regress to recovered gap timestamps"
    );
    assert_eq!(h.thread.said_count(), said_before);
    assert_eq!(h.core.calls().len(), core_before);
    assert_eq!(
        h.env
            .store()
            .read(|r| channel_positions::space_reconciled_at(r, &h.con, "spc_gap_oc"))
            .unwrap(),
        Some(now)
    );

    // Clearing in-memory tracker (simulated restart) within STALE_TTL keeps Fresh via SQLite marker.
    h.ch.history_sync().invalidate(WS, "spc_gap_oc");
    let t_dm = h.env.clock.advance(60_000);
    assert_eq!(
        h.ch.sync_space_if_stale(&viewer, "spc_gap_oc").await,
        SpaceSyncOutcome::Fresh
    );
    assert_eq!(drv.history_calls_for(oc_ext).len(), 2);

    // Subcase B: unreconciled 19-digit numeric DM with local < T0 + fresh live > T2 (now + 45s).
    let dm_ext = "7366666666666666001";
    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_gap_dm",
        "dm",
        dm_ext,
        "Gap Prod DM",
        None,
    );
    let mut dm_remote = Vec::new();
    for i in 0..2usize {
        let msg = make_remote_msg(
            dm_ext,
            &format!("om_dm_pre_{i}"),
            &format!("dm pre #{i}"),
            now - 3 * 60 * 60_000 + (i as i64) * 60_000,
        );
        dm_remote.push(msg.clone());
        ingest_live(msg).await;
    }
    for i in 0..5usize {
        dm_remote.push(make_remote_msg(
            dm_ext,
            &format!("om_dm_gap_{i}"),
            &format!("dm gap #{i}"),
            now - 60 * 60_000 + (i as i64) * 60_000,
        ));
    }
    let dm_live = make_remote_msg(dm_ext, "om_dm_live_0", "dm live after T2", t_dm - 15_000);
    dm_remote.push(dm_live.clone());
    ingest_live(dm_live).await;
    drv.set_space_history(dm_ext, dm_remote);

    let non_history_dm_before = count_non_history_messages_in_space(h.env.store(), "spc_gap_dm");
    assert_eq!(non_history_dm_before, 1);
    let said_dm_before = h.thread.said_count();
    let core_dm_before = h.core.calls().len();
    let _ = h.env.take_events();
    let out_dm = h.ch.sync_space_if_stale(&viewer, "spc_gap_dm").await;
    assert_eq!(out_dm, SpaceSyncOutcome::StartedInBackground);
    wait_for_space_event(&h.env, "spc_gap_dm").await;
    let dm_msgs = all_messages_in_space(h.env.store(), "spc_gap_dm");
    assert_eq!(dm_msgs.len(), 8);
    assert_eq!(
        dm_msgs
            .iter()
            .filter(
                |m| m.text.as_deref().is_some_and(|t| t.starts_with("dm gap #"))
                    && m.history.is_some()
            )
            .count(),
        5
    );
    assert_eq!(
        count_non_history_messages_in_space(h.env.store(), "spc_gap_dm"),
        non_history_dm_before
    );
    assert_eq!(h.thread.said_count(), said_dm_before);
    assert_eq!(h.core.calls().len(), core_dm_before);

    // Subcase C: already-reconciled space (`r_prev = now`) suffers a silent hole in `(r_prev, T2)`
    // AND has a late message (`om_overlap_late`) inside `[r_prev - OVERLAP, r_prev]` behind an
    // entire page of pre-existing local live duplicates (`ts <= r_prev`), while post-T2 live
    // messages (`t_later - 30s..`) already exist locally. Even with an unfiltered provider that
    // keeps paging past `from_ms`, descending pagination must NOT stop on duplicate message IDs
    // on Page 1; it walks Page 2, recovers `om_overlap_late`, stops once `page_oldest_ms < from_ms`,
    // and never fetches Page 3.
    let t_later = h.env.clock.advance(9 * 60_000);
    assert_eq!(t_later, now + 10 * 60_000);
    drv.set_ignore_from_ms(oc_ext, true);
    oc_remote.push(make_remote_msg(
        oc_ext,
        "om_overlap_late",
        "skewed late inside overlap",
        now - 208_000,
    ));
    for i in 0..10usize {
        oc_remote.push(make_remote_msg(
            oc_ext,
            &format!("om_gap2_{i:02}"),
            &format!("second hole #{i}"),
            now + 60_000 + (i as i64) * 20_000,
        ));
    }
    for i in 0..5usize {
        let msg = make_remote_msg(
            oc_ext,
            &format!("om_live2_{i:02}"),
            &format!("live after second hole #{i}"),
            t_later - 30_000 + (i as i64) * 5_000,
        );
        oc_remote.push(msg.clone());
        ingest_live(msg).await;
    }
    drv.set_space_history(oc_ext, oc_remote);

    let cfg = SpaceHistorySyncConfig {
        overlap_ms: 4 * 60_000,
        ..SpaceHistorySyncConfig::default()
    };
    let _ = h.env.take_events();
    let out_overlap =
        h.ch.sync_space_if_stale_with_config(&viewer, "spc_gap_oc", cfg)
            .await;
    assert_eq!(out_overlap, SpaceSyncOutcome::StartedInBackground);
    wait_for_space_event(&h.env, "spc_gap_oc").await;
    let oc_calls_after = drv.history_calls_for(oc_ext);
    assert_eq!(
        oc_calls_after.len(),
        4,
        "must walk past duplicate Page 1 to recover Page 2 overlap msg, then stop at floor < from_ms before Page 3: {oc_calls_after:?}"
    );
    assert_eq!(oc_calls_after[2].2, HistoryOrder::Desc);
    assert_eq!(oc_calls_after[3].2, HistoryOrder::Desc);
    assert_eq!(oc_calls_after[3].3.as_deref(), Some("off:50"));
    let oc_msgs_final = all_messages_in_space(h.env.store(), "spc_gap_oc");
    assert_eq!(oc_msgs_final.len(), 106);
    let overlap_msg = oc_msgs_final
        .iter()
        .find(|m| m.text.as_deref() == Some("skewed late inside overlap"))
        .expect("overlap message behind local live duplicates must be recovered");
    assert!(overlap_msg.history.is_some());
    assert_eq!(
        h.env
            .store()
            .read(|r| channel_positions::space_reconciled_at(r, &h.con, "spc_gap_oc"))
            .unwrap(),
        Some(t_later)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn v2_session_gap_backfill_runs_async_without_blocking_live_receive_and_ack() {
    let h = setup();
    let t_now = h.env.clock.now();
    let t_cursor = t_now - 30 * 60_000;
    let expired_token = "cur_expired_nonblocking";
    h.env
        .store()
        .write(|w| {
            channel_positions::save_external_token(
                w,
                WS,
                &h.con,
                V2_CURSOR_CONTAINER,
                expired_token,
                t_cursor,
            )
        })
        .unwrap();

    let drv = Arc::new(HistoryTestDriver::new(CapabilityProfile::DelegatedUser));
    drv.inner
        .mark_cursor_too_old(SyncCursor::from(expired_token));
    drv.inner.set_max_unacked_batches(4);

    let entered = Arc::new(Notify::new());
    let proceed = Arc::new(Notify::new());
    *drv.mid_rpc_gate.lock().unwrap() = Some((entered.clone(), proceed.clone()));

    for idx in 0..3usize {
        let sid = format!("spc_nb_{idx}");
        let ext = format!("oc_nb_{idx}");
        seed_space(
            h.env.store(),
            WS,
            &h.con,
            &sid,
            "group",
            &ext,
            &format!("Nonblock {idx}"),
            Some(t_cursor - 1_000),
        );
        drv.inner.upsert_space(
            SpaceMetadata {
                space_id: RemoteSpaceId::from(ext.as_str()),
                kind: V2SpaceKind::Group,
                name: format!("Nonblock {idx}"),
                topic: None,
                avatar_url: None,
                avatar_asset_id: None,
                member_count: Some(3),
                human_member_count: Some(3),
                bot_member_count: Some(0),
                external_boundary: ExternalBoundary::InternalOnly,
                shared_space_key: None,
                archived: false,
                native_url: None,
            },
            Vec::new(),
            true,
        );
        drv.set_space_history(
            &ext,
            vec![make_remote_msg(
                &ext,
                &format!("om_nb_{idx}"),
                &format!("missed {idx}"),
                t_cursor + 60_000,
            )],
        );
    }

    let cfg = V2SessionConfig {
        reconnect_base: Duration::from_millis(10),
        reconnect_max: Duration::from_millis(40),
        call_timeout: Duration::from_secs(5),
        gap_space_pacing: Duration::ZERO,
        ..V2SessionConfig::default()
    };
    let cancel = CancellationToken::new();
    let task = tokio::spawn(v2_session::run_v2_session(
        h.ch.clone(),
        WS.to_owned(),
        h.con.clone(),
        drv.clone(),
        cfg,
        cancel.clone(),
    ));

    // Background `cursor_reset` worker enters `list_history` and holds at `mid_rpc_gate`.
    entered.notified().await;

    // While `list_history` is still blocked, push a coalescable `StreamGap(GapScope::All)` and 7
    // live batches (> max_unacked_batches = 4). The live receive/ack loop MUST consume & ack all
    // 8 batches immediately without deadlocking on the flow-control window.
    drv.inner.inject_stream_gap(
        StreamGapReason::BufferOverflow,
        GapScope::All,
        TimestampMs::new(t_cursor + 10_000),
        TimestampMs::new(t_now),
    );
    for i in 0..7usize {
        drv.inner.inject_message(
            "oc_nb_0",
            PrincipalRef::human(DEFAULT_PEER_ID, "Peer"),
            ActorOrigin::Peer,
            MessageContent::plain(format!("live while backfilling #{i}")),
            None,
            None,
        );
    }

    for _ in 0..100 {
        if drv.acked_seqs().len() >= 8 && total_chan_messages(h.env.store()) >= 7 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        drv.acked_seqs().len() >= 8,
        "live ack() loop must not block while background backfill runs: acked={:?}",
        drv.acked_seqs()
    );
    assert!(total_chan_messages(h.env.store()) >= 7);
    assert_eq!(
        drv.max_concurrent_history_calls(),
        1,
        "coalesced StreamGap must stay strictly single-flight"
    );

    // Release `list_history` gate and wait for background catch-up to finish.
    proceed.notify_one();
    wait_until_ready(
        RECOVERY_WAIT_TIMEOUT,
        "StreamGap background catch-up for spc_nb_1 and spc_nb_2",
        || {
            let nb1 = count_messages_in_space(h.env.store(), "spc_nb_1");
            let nb2 = count_messages_in_space(h.env.store(), "spc_nb_2");
            if nb1 >= 1 && nb2 >= 1 {
                Ok(())
            } else {
                Err(format!(
                    "messages not reached (spc_nb_1={nb1}/1, spc_nb_2={nb2}/1)"
                ))
            }
        },
    )
    .await;
    assert_eq!(count_messages_in_space(h.env.store(), "spc_nb_1"), 1);
    assert_eq!(count_messages_in_space(h.env.store(), "spc_nb_2"), 1);
    assert_eq!(drv.max_concurrent_history_calls(), 1);

    // Session cancellation aborts an active blocked background `list_history` promptly.
    let cancel_started = Instant::now();
    let cancel_gate_entered = Arc::new(Notify::new());
    let cancel_gate_proceed = Arc::new(Notify::new());
    *drv.mid_rpc_gate.lock().unwrap() = Some((cancel_gate_entered.clone(), cancel_gate_proceed));
    drv.inner.inject_stream_gap(
        StreamGapReason::UpstreamReconnect,
        GapScope::List {
            spaces: vec![RemoteSpaceId::from("oc_nb_0")],
        },
        TimestampMs::new(t_cursor),
        TimestampMs::new(t_now),
    );
    cancel_gate_entered.notified().await;
    cancel.cancel();
    task.await.unwrap().unwrap();
    assert!(
        cancel_started.elapsed() < Duration::from_secs(2),
        "session cancel must propagate to background gap worker promptly"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn gap_backfill_enforces_pacing_budgets_auth_rate_limit_and_preserves_baseline() {
    // 1. Pacing + total request budget + S1 baseline preservation on budget exhaustion.
    {
        let h = setup();
        let t_now = h.env.clock.now();
        let t_cursor = t_now - 45 * 60_000;
        let tok = "cur_budget_1";
        h.env
            .store()
            .write(|w| {
                channel_positions::save_external_token(
                    w,
                    WS,
                    &h.con,
                    V2_CURSOR_CONTAINER,
                    tok,
                    t_cursor,
                )
            })
            .unwrap();
        let drv = Arc::new(HistoryTestDriver::new(CapabilityProfile::DelegatedUser));
        drv.inner.mark_cursor_too_old(SyncCursor::from(tok));
        for i in 0..5usize {
            seed_space(
                h.env.store(),
                WS,
                &h.con,
                &format!("spc_bud_{i}"),
                "group",
                &format!("oc_bud_{i}"),
                &format!("Budget {i}"),
                Some(t_cursor - 1_000),
            );
            drv.set_space_history(&format!("oc_bud_{i}"), Vec::new());
        }
        let cfg = V2SessionConfig {
            gap_space_pacing: Duration::from_millis(30),
            gap_max_requests: 3,
            call_timeout: Duration::from_secs(2),
            ..V2SessionConfig::default()
        };
        let started = Instant::now();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(v2_session::run_v2_session(
            h.ch.clone(),
            WS.to_owned(),
            h.con.clone(),
            drv.clone(),
            cfg,
            cancel.clone(),
        ));
        for _ in 0..100 {
            if drv.history_calls().len() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let pacing_elapsed = started.elapsed();
        tokio::time::sleep(Duration::from_millis(90)).await;
        cancel.cancel();
        task.await.unwrap().unwrap();
        assert_eq!(
            drv.history_calls().len(),
            3,
            "must cap at gap_max_requests=3"
        );
        assert!(
            pacing_elapsed >= Duration::from_millis(50),
            "30ms pacing across 3 spaces should take >= 50ms, took {pacing_elapsed:?}"
        );
        let cur = h
            .env
            .store()
            .read(|r| channel_positions::external_cursor(r, &h.con, V2_CURSOR_CONTAINER))
            .unwrap()
            .unwrap();
        assert_eq!(
            cur.updated, t_cursor,
            "S1: exhausted request budget must preserve baseline updated={t_cursor}"
        );
    }

    // 2. Time budget + S1 preservation.
    {
        let h = setup();
        let t_now = h.env.clock.now();
        let t_cursor = t_now - 45 * 60_000;
        let tok = "cur_time_1";
        h.env
            .store()
            .write(|w| {
                channel_positions::save_external_token(
                    w,
                    WS,
                    &h.con,
                    V2_CURSOR_CONTAINER,
                    tok,
                    t_cursor,
                )
            })
            .unwrap();
        let drv = Arc::new(HistoryTestDriver::new(CapabilityProfile::DelegatedUser));
        drv.inner.mark_cursor_too_old(SyncCursor::from(tok));
        *drv.history_delay.lock().unwrap() = Some(Duration::from_millis(55));
        for i in 0..4usize {
            seed_space(
                h.env.store(),
                WS,
                &h.con,
                &format!("spc_tbud_{i}"),
                "group",
                &format!("oc_tbud_{i}"),
                &format!("TBud {i}"),
                Some(t_cursor - 1_000),
            );
            drv.set_space_history(&format!("oc_tbud_{i}"), Vec::new());
        }
        let cfg = V2SessionConfig {
            gap_space_pacing: Duration::ZERO,
            gap_max_duration: Duration::from_millis(90),
            call_timeout: Duration::from_secs(2),
            ..V2SessionConfig::default()
        };
        let cancel = CancellationToken::new();
        let task = tokio::spawn(v2_session::run_v2_session(
            h.ch.clone(),
            WS.to_owned(),
            h.con.clone(),
            drv.clone(),
            cfg,
            cancel.clone(),
        ));
        tokio::time::sleep(Duration::from_millis(160)).await;
        cancel.cancel();
        task.await.unwrap().unwrap();
        assert!(
            drv.history_calls().len() < 4,
            "time budget must stop before scanning all 4 slow spaces: {:?}",
            drv.history_calls()
        );
        let cur = h
            .env
            .store()
            .read(|r| channel_positions::external_cursor(r, &h.con, V2_CURSOR_CONTAINER))
            .unwrap()
            .unwrap();
        assert_eq!(cur.updated, t_cursor);
    }

    // 3. Auth failure circuit-breaks immediately and preserves baseline.
    {
        let h = setup();
        let t_now = h.env.clock.now();
        let t_cursor = t_now - 45 * 60_000;
        let tok = "cur_auth_1";
        h.env
            .store()
            .write(|w| {
                channel_positions::save_external_token(
                    w,
                    WS,
                    &h.con,
                    V2_CURSOR_CONTAINER,
                    tok,
                    t_cursor,
                )
            })
            .unwrap();
        let drv = Arc::new(HistoryTestDriver::new(CapabilityProfile::DelegatedUser));
        drv.inner.mark_cursor_too_old(SyncCursor::from(tok));
        for i in 0..3usize {
            seed_space(
                h.env.store(),
                WS,
                &h.con,
                &format!("spc_auth_{i}"),
                "group",
                &format!("oc_auth_{i}"),
                &format!("Auth {i}"),
                Some(t_cursor - (i as i64) * 100),
            );
            drv.fail_space_history(
                &format!("oc_auth_{i}"),
                ChannelError::simple(
                    ChannelErrorCode::AuthExpired,
                    RetryDirective::Never,
                    ErrorScope::Connection,
                ),
            );
        }
        let cfg = V2SessionConfig {
            gap_space_pacing: Duration::ZERO,
            call_timeout: Duration::from_secs(2),
            ..V2SessionConfig::default()
        };
        let cancel = CancellationToken::new();
        let task = tokio::spawn(v2_session::run_v2_session(
            h.ch.clone(),
            WS.to_owned(),
            h.con.clone(),
            drv.clone(),
            cfg,
            cancel.clone(),
        ));
        tokio::time::sleep(Duration::from_millis(80)).await;
        cancel.cancel();
        task.await.unwrap().unwrap();
        assert_eq!(
            drv.history_calls().len(),
            1,
            "auth error must abort loop on first failure"
        );
        let cur = h
            .env
            .store()
            .read(|r| channel_positions::external_cursor(r, &h.con, V2_CURSOR_CONTAINER))
            .unwrap()
            .unwrap();
        assert_eq!(cur.updated, t_cursor);
    }

    // 4. Consecutive RateLimited applies backoff, circuit-breaks, and preserves baseline.
    {
        let h = setup();
        let t_now = h.env.clock.now();
        let t_cursor = t_now - 45 * 60_000;
        let tok = "cur_rl_1";
        h.env
            .store()
            .write(|w| {
                channel_positions::save_external_token(
                    w,
                    WS,
                    &h.con,
                    V2_CURSOR_CONTAINER,
                    tok,
                    t_cursor,
                )
            })
            .unwrap();
        let drv = Arc::new(HistoryTestDriver::new(CapabilityProfile::DelegatedUser));
        drv.inner.mark_cursor_too_old(SyncCursor::from(tok));
        for i in 0..5usize {
            seed_space(
                h.env.store(),
                WS,
                &h.con,
                &format!("spc_rl_{i}"),
                "group",
                &format!("oc_rl_{i}"),
                &format!("RL {i}"),
                Some(t_cursor - (i as i64) * 100),
            );
            drv.fail_space_history(
                &format!("oc_rl_{i}"),
                ChannelError::simple(
                    ChannelErrorCode::RateLimited,
                    RetryDirective::Backoff,
                    ErrorScope::TargetSpace,
                ),
            );
        }
        let cfg = V2SessionConfig {
            gap_space_pacing: Duration::ZERO,
            gap_rate_limit_backoff_base: Duration::from_millis(30),
            gap_rate_limit_backoff_max: Duration::from_millis(120),
            gap_max_consecutive_rate_limits: 2,
            call_timeout: Duration::from_secs(2),
            ..V2SessionConfig::default()
        };
        let started = Instant::now();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(v2_session::run_v2_session(
            h.ch.clone(),
            WS.to_owned(),
            h.con.clone(),
            drv.clone(),
            cfg,
            cancel.clone(),
        ));
        for _ in 0..100 {
            if drv.history_calls().len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let rl_elapsed = started.elapsed();
        tokio::time::sleep(Duration::from_millis(80)).await;
        cancel.cancel();
        task.await.unwrap().unwrap();
        assert_eq!(
            drv.history_calls().len(),
            2,
            "rate limit circuit-breaker must stop after 2 consecutive rate limits"
        );
        assert!(
            rl_elapsed >= Duration::from_millis(25),
            "expected >= 25ms backoff between rate-limited spaces, took {rl_elapsed:?}"
        );
        let cur = h
            .env
            .store()
            .read(|r| channel_positions::external_cursor(r, &h.con, V2_CURSOR_CONTAINER))
            .unwrap()
            .unwrap();
        assert_eq!(cur.updated, t_cursor);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn null_token_baseline_skips_short_reconnect_and_unsupported_driver_skips_history() {
    let h = setup();
    let t0 = h.env.clock.now();
    let drv = Arc::new(HistoryTestDriver::new(CapabilityProfile::DelegatedUser));
    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_short_1",
        "group",
        "oc_short_1",
        "Short Reconnect",
        Some(t0 - 1_000),
    );
    drv.set_space_history(
        "oc_short_1",
        vec![make_remote_msg(
            "oc_short_1",
            "om_short_1",
            "short msg",
            t0 + 1_000,
        )],
    );

    let cfg = V2SessionConfig {
        reconnect_base: Duration::from_millis(10),
        reconnect_max: Duration::from_millis(30),
        call_timeout: Duration::from_secs(2),
        gap_space_pacing: Duration::ZERO,
        ..V2SessionConfig::default()
    };

    // 1. First session saves initial `NULL`-token baseline at t0.
    let c1 = CancellationToken::new();
    let t1 = tokio::spawn(v2_session::run_v2_session(
        h.ch.clone(),
        WS.to_owned(),
        h.con.clone(),
        drv.clone(),
        cfg,
        c1.clone(),
    ));
    for _ in 0..100 {
        if drv.inner.subscriber_count() > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    c1.cancel();
    t1.await.unwrap().unwrap();

    // 2. Reconnect after 5s (< V2_BASELINE_RECONNECT_MIN_GAP = 60s): 0 list_history calls, t0 kept.
    let gap_short_ms = i64::try_from(V2_BASELINE_RECONNECT_MIN_GAP.as_millis()).unwrap() / 12;
    h.env.clock.advance(gap_short_ms);
    let c2 = CancellationToken::new();
    let t2 = tokio::spawn(v2_session::run_v2_session(
        h.ch.clone(),
        WS.to_owned(),
        h.con.clone(),
        drv.clone(),
        cfg,
        c2.clone(),
    ));
    for _ in 0..100 {
        if drv.inner.subscriber_count() > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(40)).await;
    c2.cancel();
    t2.await.unwrap().unwrap();
    assert!(
        drv.history_calls().is_empty(),
        "sub-minute NULL-token reconnect must not invoke list_history: {:?}",
        drv.history_calls()
    );
    assert_eq!(
        h.env
            .store()
            .read(|r| channel_positions::external_cursor(r, &h.con, V2_CURSOR_CONTAINER))
            .unwrap()
            .unwrap()
            .updated,
        t0
    );

    // 3. Explicit cleared live token `""` reconnects even after only 2s (< 60s) and DOES recover.
    let tok_live = "cur_live_then_expired";
    h.env
        .store()
        .write(|w| {
            channel_positions::save_external_token(w, WS, &h.con, V2_CURSOR_CONTAINER, tok_live, t0)
        })
        .unwrap();
    drv.inner.mark_cursor_too_old(SyncCursor::from(tok_live));
    let t_cleared_reconnect = h.env.clock.advance(2_000);
    let c3 = CancellationToken::new();
    let t3 = tokio::spawn(v2_session::run_v2_session(
        h.ch.clone(),
        WS.to_owned(),
        h.con.clone(),
        drv.clone(),
        cfg,
        c3.clone(),
    ));
    for _ in 0..100 {
        if count_messages_in_space(h.env.store(), "spc_short_1") >= 1
            && h.env
                .store()
                .read(|r| channel_positions::external_cursor(r, &h.con, V2_CURSOR_CONTAINER))
                .unwrap()
                .is_some_and(|c| c.updated == t_cleared_reconnect)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    c3.cancel();
    t3.await.unwrap().unwrap();
    assert_eq!(count_messages_in_space(h.env.store(), "spc_short_1"), 1);

    // 4. Driver without `supports_space_history` executes 0 `list_history` calls across
    //    `cursor_reset`, `stream_gap`, and direct `backfill_single_space`.
    let h_unsup = setup();
    let t_u0 = h_unsup.env.clock.now() - 30 * 60_000;
    let t_u1 = h_unsup.env.clock.now();
    seed_space(
        h_unsup.env.store(),
        WS,
        &h_unsup.con,
        "spc_unsup_1",
        "group",
        "oc_unsup_1",
        "Unsupported History Group",
        Some(t_u0 - 1_000),
    );
    h_unsup
        .env
        .store()
        .write(|w| {
            channel_positions::save_external_token(
                w,
                WS,
                &h_unsup.con,
                V2_CURSOR_CONTAINER,
                "cur_unsup_exp",
                t_u0,
            )
        })
        .unwrap();
    let drv_unsup = Arc::new(HistoryTestDriver::new(CapabilityProfile::MinimalTextOnly));
    let mut caps = CapabilityProfile::MinimalTextOnly.capabilities();
    caps.history = CapabilityState::unavailable(CapabilityGapReason::PlatformUnsupported);
    drv_unsup.inner.set_capabilities(caps);
    drv_unsup
        .inner
        .mark_cursor_too_old(SyncCursor::from("cur_unsup_exp"));
    let c_unsup = CancellationToken::new();
    let t_unsup = tokio::spawn(v2_session::run_v2_session(
        h_unsup.ch.clone(),
        WS.to_owned(),
        h_unsup.con.clone(),
        drv_unsup.clone(),
        cfg,
        c_unsup.clone(),
    ));
    for _ in 0..100 {
        if drv_unsup.inner.subscriber_count() > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    drv_unsup.inner.inject_stream_gap(
        StreamGapReason::BufferOverflow,
        GapScope::All,
        TimestampMs::new(t_u0),
        TimestampMs::new(t_u1),
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    c_unsup.cancel();
    t_unsup.await.unwrap().unwrap();
    assert!(drv_unsup.history_calls().is_empty());

    let bound_unsup = v2_session::register_v2_driver(
        &h_unsup.ch,
        WS,
        &h_unsup.con,
        drv_unsup.clone(),
        Duration::from_secs(2),
    )
    .await
    .unwrap();

    let single = steve_channels::history_sync::backfill_single_space(
        &h_unsup.ch,
        WS,
        &h_unsup.con,
        &bound_unsup,
        &RemoteSpaceId::from("oc_unsup_1"),
        t_u0,
        t_u1,
        HistoryOrder::Asc,
        50,
        2,
        Duration::from_secs(2),
        &CancellationToken::new(),
        "test",
    )
    .await;
    assert_eq!(single.status, SpaceBackfillStatus::Failed);
    assert_eq!(
        single.error_code,
        Some(ChannelErrorCode::CapabilityUnsupported)
    );
    assert!(drv_unsup.history_calls().is_empty());

    let recovered = v2_session::backfill_gap(
        &h_unsup.ch,
        WS,
        &h_unsup.con,
        &bound_unsup,
        &StreamGapEvent {
            reason: StreamGapReason::CursorExpired,
            affected_spaces: GapScope::All,
            from_ms: TimestampMs::new(t_u0),
            to_ms: TimestampMs::new(t_u1),
        },
        cfg,
    )
    .await;
    assert_eq!(recovered, 0);
    assert!(drv_unsup.history_calls().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn duplicate_page_token_and_future_manual_to_ms_do_not_corrupt_reconciled_at() {
    let h = setup();
    let app = channels_api::routes(h.ch.clone()).with_state(h.env.modules.clone());
    let drv = Arc::new(HistoryTestDriver::new(CapabilityProfile::DelegatedUser));
    v2_session::register_v2_driver(&h.ch, WS, &h.con, drv.clone(), Duration::from_secs(5))
        .await
        .unwrap();

    let now = h.env.clock.now();
    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_dup_tok",
        "group",
        "oc_dup_tok",
        "Dup Token Group",
        Some(now - 2 * 60 * 60_000),
    );
    drv.set_space_history(
        "oc_dup_tok",
        (0..3usize)
            .map(|i| {
                make_remote_msg(
                    "oc_dup_tok",
                    &format!("om_dup_{i}"),
                    &format!("dup page msg {i}"),
                    now - 10 * 60_000 + (i as i64) * 1_000,
                )
            })
            .collect(),
    );
    drv.set_duplicate_token_space("oc_dup_tok", true);

    // S2: Duplicate `next_page_token` returns Truncated (NOT Ok) and does not save reconciled_at.
    let viewer = Viewer::bare(WS, ME);
    let out =
        h.ch.sync_space_if_stale_with_config(
            &viewer,
            "spc_dup_tok",
            SpaceHistorySyncConfig {
                page_limit: 2,
                max_pages: 5,
                ..SpaceHistorySyncConfig::default()
            },
        )
        .await;
    assert!(
        matches!(
            out,
            SpaceSyncOutcome::Synced {
                status: SpaceBackfillStatus::Truncated,
                ..
            }
        ),
        "duplicate next_page_token must downgrade status to Truncated, got {out:?}"
    );
    assert_eq!(
        h.env
            .store()
            .read(|r| channel_positions::space_sync_state(r, &h.con, "spc_dup_tok"))
            .unwrap(),
        SpaceSyncState::default(),
        "truncated duplicate-token backfill must not persist reconciled_at or tail"
    );

    // S3: Manual backfill with future `to_ms = now + 2d` clamps persisted reconciled timestamp to `<= done_now`.
    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_fut_bf",
        "group",
        "oc_fut_bf",
        "Future Bound",
        Some(now - 30 * 60_000),
    );
    drv.set_space_history(
        "oc_fut_bf",
        vec![make_remote_msg(
            "oc_fut_bf",
            "om_fut_1",
            "past msg inside wide range",
            now - 5 * 60_000,
        )],
    );
    let url = format!("/channels/connections/{}/backfill", h.con);
    let (st, _) = api_call(
        &app,
        WS,
        ME,
        "POST",
        &url,
        Some(json!({
            "space_ids": ["spc_fut_bf"],
            "from_ms": now - 25 * 60 * 60_000,
            "to_ms": now + 2 * 86_400_000,
        })),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        h.env
            .store()
            .read(|r| channel_positions::space_reconciled_at(r, &h.con, "spc_fut_bf"))
            .unwrap(),
        Some(now),
        "S3: space_reconciled_at must clamp future req.to_ms to done_now"
    );

    // Advancing 6 minutes (> STALE_TTL) makes the populated space stale again instead of masking for 2 days.
    let follow_now = h.env.clock.advance(6 * 60_000);
    let follow = h.ch.sync_space_if_stale(&viewer, "spc_fut_bf").await;
    assert_eq!(
        follow,
        SpaceSyncOutcome::StartedInBackground,
        "clamped populated space must start background sync once STALE_TTL elapses, got {follow:?}"
    );
    wait_until("spc_fut_bf follow-up advances space_reconciled_at", || {
        h.env
            .store()
            .read(|r| channel_positions::space_reconciled_at(r, &h.con, "spc_fut_bf"))
            .unwrap()
            == Some(follow_now)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn on_demand_truncated_busy_space_anchors_tail_without_claiming_gap_reconciled_and_reopens_incrementally()
 {
    let h = setup();
    let app = channels_api::routes(h.ch.clone()).with_state(h.env.modules.clone());
    let drv = Arc::new(HistoryTestDriver::new(CapabilityProfile::DelegatedUser));
    v2_session::register_v2_driver(&h.ch, WS, &h.con, drv.clone(), Duration::from_secs(5))
        .await
        .unwrap();
    let viewer = Viewer::bare(WS, ME);
    let t0 = h.env.clock.now();

    // Part A: Unreconciled busy group with 600 messages inside the 24h lookback (> 10 pages × 50).
    let busy_ext = "oc_busy_trunc_01";
    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_busy_trunc",
        "group",
        busy_ext,
        "Busy Truncated Group",
        Some(t0 - 10_000),
    );
    let mut remote_msgs = Vec::with_capacity(600);
    for i in 0..600usize {
        let ts = t0 - 10 * 60 * 60_000 + (i as i64) * 50_000;
        remote_msgs.push(make_remote_msg(
            busy_ext,
            &format!("om_busy_{i:04}"),
            &format!("busy msg {i}"),
            ts,
        ));
    }
    let oldest_500_ms = remote_msgs[100].created_at.as_i64();
    drv.set_space_history(busy_ext, remote_msgs.clone());

    // Open #1 (empty locally): allow debug-mode ingestion of 500 messages to settle within test
    // bounds; hits max_pages=10 (500 msgs), returns Truncated, records tail `[oldest_500_ms + 1, t0)`
    // without claiming `reconciled_at`.
    let _ = h.env.take_events();
    let out_1 =
        h.ch.sync_space_if_stale_with_config(
            &viewer,
            "spc_busy_trunc",
            SpaceHistorySyncConfig {
                open_wait: Duration::from_secs(30),
                ..SpaceHistorySyncConfig::default()
            },
        )
        .await;
    assert_eq!(
        out_1,
        SpaceSyncOutcome::Synced {
            recovered: 500,
            duplicates: 0,
            status: SpaceBackfillStatus::Truncated,
        }
    );
    assert_eq!(drv.history_calls_for(busy_ext).len(), 10);
    assert_eq!(
        count_messages_in_space(h.env.store(), "spc_busy_trunc"),
        500
    );
    assert_eq!(
        h.env
            .store()
            .read(|r| channel_positions::space_sync_state(r, &h.con, "spc_busy_trunc"))
            .unwrap(),
        SpaceSyncState {
            reconciled_at: None,
            tail: Some(SpaceSyncTail {
                from_ms: oldest_500_ms + 1,
                to_ms: t0,
            }),
        }
    );

    // Restart simulation (`invalidate`) + reopen 30s later (< STALE_TTL): SQLite `tail` keeps it Fresh.
    h.ch.history_sync().invalidate(WS, "spc_busy_trunc");
    h.env.clock.advance(30_000);
    assert_eq!(
        h.ch.sync_space_if_stale(&viewer, "spc_busy_trunc").await,
        SpaceSyncOutcome::Fresh
    );
    assert_eq!(drv.history_calls_for(busy_ext).len(), 10);

    // Advance past TTL (+6m total from t0) and append 2 new messages; reopen must run only 1
    // incremental RPC anchored at `t0 - OVERLAP` rather than re-walking 10 pages from `now - 24h`.
    let t2 = h.env.clock.advance(5 * 60_000 + 30_000);
    assert_eq!(t2, t0 + 6 * 60_000);
    remote_msgs.push(make_remote_msg(
        busy_ext,
        "om_busy_new_1",
        "busy new 1",
        t2 - 20_000,
    ));
    remote_msgs.push(make_remote_msg(
        busy_ext,
        "om_busy_new_2",
        "busy new 2",
        t2 - 10_000,
    ));
    drv.set_space_history(busy_ext, remote_msgs);

    assert!(
        has_space_event(&h.env.take_events(), "spc_busy_trunc"),
        "out_1 Synced must publish its ChannelsEvent::Space before returning"
    );
    let out_2 = h.ch.sync_space_if_stale(&viewer, "spc_busy_trunc").await;
    assert_eq!(out_2, SpaceSyncOutcome::StartedInBackground);
    wait_for_space_event(&h.env, "spc_busy_trunc").await;

    let calls_after_reopen = drv.history_calls_for(busy_ext);
    assert_eq!(
        calls_after_reopen.len(),
        11,
        "truncated reopen must run 1 incremental RPC instead of 10 duplicate pages: {calls_after_reopen:?}"
    );
    assert_eq!(calls_after_reopen[10].0, t0 - SPACE_HISTORY_OVERLAP_MS);
    assert_eq!(calls_after_reopen[10].1, t2);
    assert_eq!(calls_after_reopen[10].2, HistoryOrder::Desc);
    assert_eq!(
        count_messages_in_space(h.env.store(), "spc_busy_trunc"),
        502
    );
    // Older 100-message gap before `oldest_500_ms + 1` must remain unreconciled (`reconciled_at == None`).
    assert_eq!(
        h.env
            .store()
            .read(|r| channel_positions::space_sync_state(r, &h.con, "spc_busy_trunc"))
            .unwrap(),
        SpaceSyncState {
            reconciled_at: None,
            tail: Some(SpaceSyncTail {
                from_ms: oldest_500_ms + 1,
                to_ms: t2,
            }),
        }
    );

    // Narrow manual backfill covering `[t0 - 11h, oldest_500_ms + 60s)` heals the older 100
    // messages (`count == 602`) without reaching the full lookback horizon, so `reconciled_at`
    // stays `None` and `tail` remains anchored.
    let bf_url = format!("/channels/connections/{}/backfill", h.con);
    let (st, _) = api_call(
        &app,
        WS,
        ME,
        "POST",
        &bf_url,
        Some(json!({
            "space_ids": ["spc_busy_trunc"],
            "from_ms": t0 - 11 * 60 * 60_000,
            "to_ms": oldest_500_ms + 60_000,
        })),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        count_messages_in_space(h.env.store(), "spc_busy_trunc"),
        602
    );
    assert_eq!(
        h.env
            .store()
            .read(|r| channel_positions::space_sync_state(r, &h.con, "spc_busy_trunc"))
            .unwrap(),
        SpaceSyncState {
            reconciled_at: None,
            tail: Some(SpaceSyncTail {
                from_ms: oldest_500_ms + 1,
                to_ms: t2,
            }),
        }
    );

    // Full-horizon manual backfill (`from_ms <= done_now - SPACE_HISTORY_MAX_LOOKBACK_MS`) covering
    // up to `tail.from_ms` promotes `reconciled_at = Some(t2)` and clears `tail`.
    let (st, _) = api_call(
        &app,
        WS,
        ME,
        "POST",
        &bf_url,
        Some(json!({
            "space_ids": ["spc_busy_trunc"],
            "from_ms": t0 - SPACE_HISTORY_MAX_LOOKBACK_MS - 60_000,
            "to_ms": oldest_500_ms + 60_000,
            "max_pages": 5,
        })),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        count_messages_in_space(h.env.store(), "spc_busy_trunc"),
        602
    );
    assert_eq!(
        h.env
            .store()
            .read(|r| channel_positions::space_sync_state(r, &h.con, "spc_busy_trunc"))
            .unwrap(),
        SpaceSyncState {
            reconciled_at: Some(t2),
            tail: None,
        }
    );

    // Part B: Previously reconciled group experiences a burst (> page_limit * max_pages) past TTL.
    let burst_ext = "oc_burst_trunc_01";
    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_burst_trunc",
        "group",
        burst_ext,
        "Burst Group",
        Some(t2 - 30 * 60_000),
    );
    let r_prev = t2;
    h.env
        .store()
        .write(|w| {
            channel_positions::save_space_reconciled_at(
                w,
                WS,
                &h.con,
                "spc_burst_trunc",
                r_prev,
                r_prev,
            )
        })
        .unwrap();

    let t_burst = h.env.clock.advance(10 * 60_000);
    let mut burst_msgs: Vec<_> = (0..120usize)
        .map(|i| {
            make_remote_msg(
                burst_ext,
                &format!("om_burst_{i:03}"),
                &format!("burst {i}"),
                r_prev + 1_000 + (i as i64) * 4_000,
            )
        })
        .collect();
    let oldest_60_ms = burst_msgs[60].created_at.as_i64();
    drv.set_space_history(burst_ext, burst_msgs.clone());

    let burst_cfg = SpaceHistorySyncConfig {
        page_limit: 20,
        max_pages: 3,
        open_wait: TEST_WAIT_TIMEOUT,
        ..SpaceHistorySyncConfig::default()
    };
    let _ = h.env.take_events();
    let b1 =
        h.ch.sync_space_if_stale_with_config(&viewer, "spc_burst_trunc", burst_cfg)
            .await;
    assert_eq!(
        b1,
        SpaceSyncOutcome::Synced {
            recovered: 60,
            duplicates: 0,
            status: SpaceBackfillStatus::Truncated,
        }
    );
    assert_eq!(drv.history_calls_for(burst_ext).len(), 3);
    // `reconciled_at` remains pinned at `r_prev` while `tail` anchors the recovered upper edge.
    assert_eq!(
        h.env
            .store()
            .read(|r| channel_positions::space_sync_state(r, &h.con, "spc_burst_trunc"))
            .unwrap(),
        SpaceSyncState {
            reconciled_at: Some(r_prev),
            tail: Some(SpaceSyncTail {
                from_ms: oldest_60_ms + 1,
                to_ms: t_burst,
            }),
        }
    );

    let t_burst_reopen = h.env.clock.advance(6 * 60_000);
    burst_msgs.push(make_remote_msg(
        burst_ext,
        "om_burst_after",
        "burst followup",
        t_burst_reopen - 5_000,
    ));
    drv.set_space_history(burst_ext, burst_msgs);

    assert!(
        has_space_event(&h.env.take_events(), "spc_burst_trunc"),
        "b1 Synced must publish its ChannelsEvent::Space before returning"
    );
    let b2 =
        h.ch.sync_space_if_stale_with_config(&viewer, "spc_burst_trunc", burst_cfg)
            .await;
    assert_eq!(b2, SpaceSyncOutcome::StartedInBackground);
    wait_for_space_event(&h.env, "spc_burst_trunc").await;

    let burst_calls = drv.history_calls_for(burst_ext);
    assert_eq!(
        burst_calls.len(),
        4,
        "reopen after burst must use 1 incremental RPC"
    );
    assert_eq!(burst_calls[3].0, t_burst - SPACE_HISTORY_OVERLAP_MS);
    assert_eq!(burst_calls[3].1, t_burst_reopen);
    assert_eq!(
        h.env
            .store()
            .read(|r| channel_positions::space_sync_state(r, &h.con, "spc_burst_trunc"))
            .unwrap(),
        SpaceSyncState {
            reconciled_at: Some(r_prev),
            tail: Some(SpaceSyncTail {
                from_ms: oldest_60_ms + 1,
                to_ms: t_burst_reopen,
            }),
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn on_demand_open_with_local_records_returns_immediately_while_empty_space_waits_bounded() {
    use steve_channel_api::{InboundEnvelope, InboundEvent};
    use steve_channels::inbound_v2::{self, InboundV2Outcome};

    let h = setup();
    let drv = Arc::new(HistoryTestDriver::new(CapabilityProfile::DelegatedUser));
    v2_session::register_v2_driver(&h.ch, WS, &h.con, drv.clone(), Duration::from_secs(5))
        .await
        .unwrap();
    let bound = h.ch.drivers().get(&h.con).expect("bound driver");
    let viewer = Viewer::bare(WS, ME);
    let now = h.env.clock.now();

    // 1. Populated space (has 1 row in `chan_messages`): open returns StartedInBackground without
    //    waiting on a slow RPC, coalesces concurrent callers, and emits ChannelsEvent::Space when new
    //    messages arrive.
    let pop_ext = "oc_open_populated";
    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_open_pop",
        "group",
        pop_ext,
        "Populated Group",
        Some(now - 20 * 60_000),
    );
    let local_msg = make_remote_msg(pop_ext, "om_pop_0", "already local", now - 20 * 60_000);
    let out_live = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("live:om_pop_0"),
            cursor: None,
            occurred_at: local_msg.created_at,
            time_precision_ms: 1000,
            received_at: local_msg.created_at,
            payload: InboundEvent::MessageCreated(local_msg.clone()),
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        out_live,
        InboundV2Outcome::StoredMessage {
            duplicate: false,
            ..
        }
    ));
    let remote_new = make_remote_msg(pop_ext, "om_pop_1", "new in background", now - 60_000);
    drv.set_space_history(pop_ext, vec![local_msg.clone(), remote_new.clone()]);

    let _ = h.env.take_events();
    *drv.history_delay.lock().unwrap() = Some(Duration::from_millis(250));
    let slow_cfg = SpaceHistorySyncConfig {
        open_wait: Duration::from_secs(2),
        ..SpaceHistorySyncConfig::default()
    };
    let t0_wall = Instant::now();
    let (o1, o2) = tokio::join!(
        h.ch.sync_space_if_stale_with_config(&viewer, "spc_open_pop", slow_cfg),
        h.ch.sync_space_if_stale_with_config(&viewer, "spc_open_pop", slow_cfg),
    );
    let elapsed_pop = t0_wall.elapsed();

    assert!(
        matches!(o1, SpaceSyncOutcome::StartedInBackground)
            && matches!(o2, SpaceSyncOutcome::StartedInBackground),
        "populated space open must return StartedInBackground: o1={o1:?} o2={o2:?}"
    );
    assert!(
        elapsed_pop < Duration::from_millis(180),
        "populated space open blocked {elapsed_pop:?} instead of returning immediately"
    );
    wait_for_space_event(&h.env, "spc_open_pop").await;
    *drv.history_delay.lock().unwrap() = None;
    assert_eq!(drv.history_calls_for(pop_ext).len(), 1);
    assert_eq!(count_messages_in_space(h.env.store(), "spc_open_pop"), 2);

    // 2. Reopen populated space past TTL when 0 new messages exist: returns immediately and emits 0
    //    spurious ChannelsEvent::Space events.
    let later = h.env.clock.advance(6 * 60_000);
    let _ = h.env.take_events();
    let o3 =
        h.ch.sync_space_if_stale_with_config(&viewer, "spc_open_pop", slow_cfg)
            .await;
    assert_eq!(o3, SpaceSyncOutcome::StartedInBackground);
    wait_until("reconciled_at advances with 0 recovered messages", || {
        h.env
            .store()
            .read(|r| channel_positions::space_reconciled_at(r, &h.con, "spc_open_pop"))
            .unwrap()
            == Some(later)
    })
    .await;
    let spurious = h.env.take_events().into_iter().any(|e| {
        matches!(
            e,
            BusEvent::Domain(steve_types::DomainEvent::Channels(
                ChannelsEvent::Space { ws, id, .. }
            )) if ws.as_str() == WS && id.as_str() == "spc_open_pop"
        )
    });
    assert!(
        !spurious,
        "0-recovered background sync on populated space must not emit ChannelsEvent::Space"
    );

    // 3. Empty space (0 rows in `chan_messages`, even with `spaces.last_message` metadata present):
    //    still waits bounded up to `open_wait` and coalesces concurrent callers.
    let empty_fast_ext = "oc_open_empty_fast";
    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_open_empty_fast",
        "group",
        empty_fast_ext,
        "Empty Fast Group",
        Some(later - 20 * 60_000),
    );
    drv.set_space_history(
        empty_fast_ext,
        vec![make_remote_msg(
            empty_fast_ext,
            "om_ef_1",
            "empty recovered",
            later - 60_000,
        )],
    );
    *drv.history_delay.lock().unwrap() = Some(Duration::from_millis(40));
    let empty_cfg = SpaceHistorySyncConfig {
        open_wait: Duration::from_secs(1),
        ..SpaceHistorySyncConfig::default()
    };
    let (e1, e2, e3) = tokio::join!(
        h.ch.sync_space_if_stale_with_config(&viewer, "spc_open_empty_fast", empty_cfg),
        h.ch.sync_space_if_stale_with_config(&viewer, "spc_open_empty_fast", empty_cfg),
        h.ch.sync_space_if_stale_with_config(&viewer, "spc_open_empty_fast", empty_cfg),
    );
    *drv.history_delay.lock().unwrap() = None;
    let empty_res = [e1, e2, e3];
    assert_eq!(
        empty_res
            .iter()
            .filter(|r| matches!(r, SpaceSyncOutcome::Synced { recovered: 1, .. }))
            .count(),
        1,
        "{empty_res:?}"
    );
    assert_eq!(
        empty_res
            .iter()
            .filter(|r| matches!(r, SpaceSyncOutcome::Coalesced { recovered: 1, .. }))
            .count(),
        2,
        "{empty_res:?}"
    );
    assert_eq!(drv.history_calls_for(empty_fast_ext).len(), 1);

    // 4. Empty space whose RPC exceeds `open_wait` waits bounded and returns TimedOutInBackground,
    //    then emits ChannelsEvent::Space when background finishes.
    let empty_slow_ext = "oc_open_empty_slow";
    seed_space(
        h.env.store(),
        WS,
        &h.con,
        "spc_open_empty_slow",
        "group",
        empty_slow_ext,
        "Empty Slow Group",
        Some(later - 20 * 60_000),
    );
    drv.set_space_history(empty_slow_ext, Vec::new());
    let entered = Arc::new(Notify::new());
    let proceed = Arc::new(Notify::new());
    *drv.mid_rpc_gate.lock().unwrap() = Some((entered.clone(), proceed.clone()));
    let _ = h.env.take_events();
    let t_empty_wall = Instant::now();
    let slow_empty =
        h.ch.sync_space_if_stale_with_config(
            &viewer,
            "spc_open_empty_slow",
            SpaceHistorySyncConfig {
                open_wait: Duration::from_millis(60),
                ..SpaceHistorySyncConfig::default()
            },
        )
        .await;
    let waited = t_empty_wall.elapsed();
    assert_eq!(slow_empty, SpaceSyncOutcome::TimedOutInBackground);
    assert!(
        waited >= Duration::from_millis(50) && waited < Duration::from_millis(500),
        "empty slow open should wait bounded near 60ms, got {waited:?}"
    );
    entered.notified().await;
    proceed.notify_one();
    wait_for_space_event(&h.env, "spc_open_empty_slow").await;
}
