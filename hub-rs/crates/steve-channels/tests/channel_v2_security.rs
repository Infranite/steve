//! Standalone security & reliability regression suite for `channel.v2` (Lane S: B1, B6, B8, B9,
//! S4, S6, S9), exercising real production entrypoints (`v2_session`, `avatars`, `api::routes`).

#[path = "support/digest_env.rs"]
mod digest_env;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use digest_env::TestEnv;
use serde_json::json;
use steve_channel_api::{
    AckBatchReq, ActorOrigin, AssetId, AuthState, AuthStateEvent, CapabilityKey,
    ChannelCapabilities, ChannelDriver, ChannelError, ChannelErrorCode, ChannelHello, CloseTurnReq,
    ConfigureCapabilitiesReq, DeleteMessageReq, DepartmentListPage, DepartmentListReq,
    DepartmentMembersReq, DirectoryLookupReq, DirectoryLookupRes, DirectorySearchReq,
    DirectorySelfContext, DisconnectReq, DisconnectRes, DriverHealth, EditMessageReq, EditReceipt,
    ErrorScope, EventId, ExpandForwardReq, ExternalBoundary, ForwardedBundle, GapScope,
    GetMessagesReq, HistoryPage, HistoryReq, IdentityKey, IdentityKeyKind, InboundBatch,
    InboundEnvelope, InboundEvent, InteractionAck, InteractionId, MarkReadReq, MediaDownloadReq,
    MediaPayload, MediaUploadReq, MediaUploadRes, MemberListPage, MemberListReq, MessageContent,
    MessageCreatedEvent, MessageLocator, MessageReceipt, OpenDirectSpaceReq, OpenTurnReq,
    OrgMemberProfile, OrgPersonPage, OrgPersonRecord, PlatformMessageId, PrincipalRef,
    ProactiveNotifyReq, ProfileCallReq, ProfileCallRes, ProfileLookupReq, ProfileLookupRes,
    PromptApprovalReq, PromptHumanInputReq, ReactionReceipt, ReactionReq, RealmId, RemoteSpaceId,
    RetryDirective, SearchReq, SendMessageReq, SettleApprovalReq, SettleHumanInputReq,
    SpaceListPage, SpaceListReq, SpaceMetadata, StreamGapEvent, StreamGapReason, SubscribeFrom,
    SubscribeReq, SubscribeRes, SubscriptionId, SyncCursor, TenantInfo, ThreadHistoryReq,
    TimestampMs, TurnEventReq, TurnHandle, TurnReceipt, TypingReq,
};
use steve_channels::Channels;
use steve_channels::avatars::{self, AvatarError};
use steve_channels::fake::channel::FakeChannel;
use steve_channels::fake::v2::{CapabilityProfile, FakeChannelDriver};
use steve_channels::v2_session::{
    self, DIRECTORY_READ_CAP, V2_CURSOR_CONTAINER, V2SessionConfig, V2SessionError,
};
use steve_flow::testkit::FakeCore;
use steve_flow::{FlowSetup, LinearExecutor};
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::testkit::{ME, OTHER, WS, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_store::base::Viewer;
use steve_store::channel_positions;
use steve_store::channel_spaces::v2::{self as space_v2, SpaceV2MetaUpdate};
use steve_store::connections::v2 as conn_v2;
use steve_store::{Accounts, MergeProposals};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

/// Minimal valid 1×1 PNG payload for raster avatar sniffing tests.
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

struct Harness {
    env: TestEnv,
    _keys: TempDir,
    ch: Channels,
    con: String,
}

fn setup(enable_directory_read: bool) -> Harness {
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
        .build();
    let (con, _bot_acc) =
        FakeChannel::seed_connection(env.store(), &caller(WS, ME), None).expect("connection");
    if enable_directory_read {
        set_connection_caps(
            env.store(),
            &con,
            &["msg.receive", "msg.send", DIRECTORY_READ_CAP],
        );
    }
    Harness {
        env,
        _keys: keys,
        ch,
        con,
    }
}

fn set_connection_caps(store: &steve_store::Store, conn_id: &str, caps: &[&str]) {
    steve_store::testkit::channels::set_connection_caps(store, conn_id, caps).unwrap();
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    use std::fmt::Write as _;
    let digest = sha2::Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Delegating wrapper around `FakeChannelDriver` allowing targeted fault injection and call
/// observation without modifying `FakeChannelDriver`.
struct InterceptDriver {
    inner: Arc<FakeChannelDriver>,
    configure_calls: Mutex<Vec<Vec<CapabilityKey>>>,
    dir_ctx_override: Mutex<Option<DirectorySelfContext>>,
    download_calls: AtomicUsize,
    download_delay: Mutex<Option<Duration>>,
    download_payload_override: Mutex<Option<MediaPayload>>,
    fail_ack: AtomicBool,
    acked_seqs: Mutex<Vec<u64>>,
    subscribe_calls: AtomicUsize,
    subscribe_override_err: Mutex<Option<ChannelError>>,
    subscribe_batches: Mutex<Option<Vec<InboundBatch>>>,
    subscribe_rounds: Mutex<VecDeque<Vec<InboundBatch>>>,
    on_second_subscribe: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    history_duplicate_token: AtomicBool,
    history_calls: AtomicUsize,
    history_delay: Mutex<Option<Duration>>,
}

impl InterceptDriver {
    fn new(profile: CapabilityProfile) -> Self {
        Self {
            inner: Arc::new(FakeChannelDriver::new(profile)),
            configure_calls: Mutex::new(Vec::new()),
            dir_ctx_override: Mutex::new(None),
            download_calls: AtomicUsize::new(0),
            download_delay: Mutex::new(None),
            download_payload_override: Mutex::new(None),
            fail_ack: AtomicBool::new(false),
            acked_seqs: Mutex::new(Vec::new()),
            subscribe_calls: AtomicUsize::new(0),
            subscribe_override_err: Mutex::new(None),
            subscribe_batches: Mutex::new(None),
            subscribe_rounds: Mutex::new(VecDeque::new()),
            on_second_subscribe: Mutex::new(None),
            history_duplicate_token: AtomicBool::new(false),
            history_calls: AtomicUsize::new(0),
            history_delay: Mutex::new(None),
        }
    }
}

#[async_trait]
impl ChannelDriver for InterceptDriver {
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
        self.configure_calls
            .lock()
            .unwrap()
            .push(req.enabled_capabilities.clone());
        self.inner.configure_capabilities(req).await
    }
    async fn subscribe(
        &self,
        req: SubscribeReq,
    ) -> Result<(SubscribeRes, mpsc::Receiver<InboundBatch>), ChannelError> {
        let call = self.subscribe_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if call == 2
            && let Some(hook) = self.on_second_subscribe.lock().unwrap().take()
        {
            hook();
        }
        if let Some(err) = self.subscribe_override_err.lock().unwrap().take() {
            return Err(err);
        }
        let queued = self
            .subscribe_rounds
            .lock()
            .unwrap()
            .pop_front()
            .or_else(|| self.subscribe_batches.lock().unwrap().take());
        if let Some(batches) = queued {
            let (tx, rx) = mpsc::channel(16);
            for b in batches {
                let _ = tx.send(b).await;
            }
            return Ok((
                SubscribeRes {
                    subscription: SubscriptionId::from("sub_intercept"),
                    watermark_ms: TimestampMs::now_utc(),
                    resumed: matches!(req.from, SubscribeFrom::Resume { .. }),
                    next_seq: 1,
                },
                rx,
            ));
        }
        self.inner.subscribe(req).await
    }
    async fn ack(&self, req: AckBatchReq) -> Result<(), ChannelError> {
        if self.fail_ack.load(Ordering::SeqCst) {
            return Err(ChannelError::simple(
                ChannelErrorCode::UpstreamUnavailable,
                RetryDirective::Backoff,
                ErrorScope::Operation,
            ));
        }
        self.acked_seqs.lock().unwrap().push(req.seq);
        if req.subscription.as_str() == "sub_intercept" {
            return Ok(());
        }
        self.inner.ack(req).await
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
        if let Some(ctx) = self.dir_ctx_override.lock().unwrap().clone() {
            return Ok(ctx);
        }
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
        self.history_calls.fetch_add(1, Ordering::SeqCst);
        let delay = *self.history_delay.lock().unwrap();
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
        if self.history_duplicate_token.load(Ordering::SeqCst) {
            return Ok(HistoryPage {
                messages: Vec::new(),
                next_page_token: Some("stuck_tok_same".to_owned()),
                complete: false,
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
        self.download_calls.fetch_add(1, Ordering::SeqCst);
        let delay = *self.download_delay.lock().unwrap();
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
        if let Some(override_payload) = self.download_payload_override.lock().unwrap().clone() {
            return Ok(override_payload);
        }
        self.inner.download_media(req).await
    }
    async fn upload_media(&self, req: MediaUploadReq) -> Result<MediaUploadRes, ChannelError> {
        self.inner.upload_media(req).await
    }
    async fn profile_call(&self, req: ProfileCallReq) -> Result<ProfileCallRes, ChannelError> {
        self.inner.profile_call(req).await
    }
}

fn api_app(h: &Harness) -> Router {
    steve_channels::api::routes(h.ch.clone())
        .layer(axum::Extension(caller(WS, ME)))
        .with_state(h.env.modules.clone())
}

#[tokio::test(flavor = "multi_thread")]
async fn b1_directory_sync_never_merges_peer_into_owner_me_and_opens_proposal() {
    let h = setup(true);
    let me_id = h
        .env
        .store()
        .write(|w| -> steve_modules::ApiResult<String> {
            let me = steve_modules::contacts::service::ensure_base(w, &caller(WS, ME))?;
            steve_modules::accounts::service::ensure_seeds(w, WS)?;
            Accounts(w).insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: "mail".into(),
                    family: "email".into(),
                    party_id: me.id.clone(),
                    kind: "work_email".into(),
                    handle: "ada@example.com".into(),
                    handle_display: "ada@example.com".into(),
                    display_name: me.name.clone(),
                    verified: true,
                    confidence: 1.0,
                    source: "manual".into(),
                    source_label: "手动".into(),
                },
            )?;
            Ok(me.id)
        })
        .unwrap();

    // FakeChannelDriver(DelegatedUser) reports a colleague whose email collides with owner's email.
    let drv = Arc::new(InterceptDriver::new(CapabilityProfile::DelegatedUser));
    let mut peer_principal = PrincipalRef::human("peer_impostor", "Colleague Ada");
    peer_principal.cross_app_keys.push(IdentityKey {
        kind: IdentityKeyKind::Email,
        value: "ada@example.com".into(),
    });
    peer_principal.avatar_url = Some("https://evil.example/track.png".into());
    peer_principal.avatar_asset_id = Some(AssetId::from("party_avatar_1"));
    *drv.dir_ctx_override.lock().unwrap() = Some(DirectorySelfContext {
        tenant: TenantInfo::enterprise("fake-realm-1", "Fake Workspace"),
        self_profile: OrgMemberProfile {
            department_chain: Vec::new(),
            title: Some("Owner".into()),
            work_location: None,
            manager_id: None,
            active: true,
        },
        manager_chain: Vec::new(),
        direct_reports: vec![OrgPersonRecord {
            principal: peer_principal,
            tenant_key: Some(RealmId::from("fake-realm-1")),
            department_chain: Vec::new(),
            title: Some("Engineer".into()),
            manager_id: None,
            active: true,
        }],
    });
    *drv.download_payload_override.lock().unwrap() = Some(MediaPayload {
        bytes: TINY_PNG.to_vec(),
        mime: "image/png".into(),
        sha256_hex: sha256_hex(TINY_PNG),
    });

    let (self_con, _) =
        FakeChannel::seed_connection(h.env.store(), &caller(WS, ME), Some("u_me_self_dir"))
            .expect("personal mode=self connection");
    set_connection_caps(
        h.env.store(),
        &self_con,
        &["msg.receive", "msg.send", DIRECTORY_READ_CAP],
    );

    let bound =
        v2_session::register_v2_driver(&h.ch, WS, &self_con, drv.clone(), Duration::from_secs(5))
            .await
            .unwrap();
    let synced = v2_session::sync_enterprise_directory_anchor(
        &h.ch,
        WS,
        &self_con,
        &bound,
        Duration::from_secs(5),
    )
    .await;
    assert!(synced >= 2);

    // B1: Impostor colleague MUST stay on a distinct party (NEVER merged into owner "me") AND
    // open a `party_merge` approval proposal.
    let peer_party_id = h
        .env
        .store()
        .read(|r| -> steve_store::Result<String> {
            let acc_id = Accounts(r)
                .by_handle(WS, "slack_user", "peer_impostor")?
                .expect("peer account");
            let acc = Accounts(r).get(&acc_id)?.unwrap();
            assert_ne!(
                acc.party_id, me_id,
                "external directory colleague MUST NOT merge into owner me"
            );
            let pending = MergeProposals(r).pending(WS)?;
            assert!(
                pending
                    .iter()
                    .any(|p| p.from == acc.party_id && p.into == me_id),
                "collision with owner me must open a party_merge proposal"
            );
            Ok(acc.party_id)
        })
        .unwrap();

    // B6: Peer's avatar MUST NOT persist external `https://evil.example/track.png`, and MUST serve
    // via same-origin `/api/parties/{id}/avatar` with raster sniff + security headers + cache.
    h.env
        .store()
        .read(|r| -> steve_store::Result<()> {
            let p = r.contacts().party(&peer_party_id)?.unwrap();
            let url = p.avatar.get("url").and_then(|v| v.as_str());
            assert_eq!(
                url,
                Some(format!("/api/parties/{peer_party_id}/avatar").as_str())
            );
            assert_eq!(
                p.avatar.get("asset_id").and_then(|v| v.as_str()),
                Some("party_avatar_1")
            );
            Ok(())
        })
        .unwrap();

    let app = api_app(&h);
    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!("/parties/{peer_party_id}/avatar"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get("content-type").unwrap(), "image/png");
    assert_eq!(
        resp.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
    assert_eq!(
        resp.headers().get("content-security-policy").unwrap(),
        "default-src 'none'; sandbox"
    );
    assert_eq!(
        resp.headers().get("cache-control").unwrap(),
        "private, max-age=300"
    );

    // F2: A second workspace member (`OTHER`) MUST get 404 NotFound when fetching `peer_party_id`'s
    // avatar backed exclusively by `ME`'s private `mode=self` connection (even when cached by ME).
    let me_viewer = Viewer::bare(WS, ME);
    let me_avatar = avatars::fetch_party_avatar(&h.ch, &me_viewer, &peer_party_id)
        .await
        .expect("ME can fetch party avatar via ME's own connection");
    assert_eq!(me_avatar.mime, "image/png");
    let other_viewer = Viewer::bare(WS, OTHER);
    let other_err = avatars::fetch_party_avatar(&h.ch, &other_viewer, &peer_party_id)
        .await
        .expect_err(
            "OTHER must be denied party avatar backed only by ME's private self connection",
        );
    assert_eq!(other_err, AvatarError::NotFound);
}

#[tokio::test(flavor = "multi_thread")]
async fn b9_directory_read_revocation_and_self_context_validation() {
    // 1. Without `directory.read`, handshake MUST NOT bind org_party_id, `effective_hello()` MUST
    //    mark `directory` unavailable, `configure_capabilities` MUST omit `Directory`, and
    //    `sync_enterprise_directory_anchor` MUST NOT call `directory_self_context`.
    let h = setup(false);
    let drv = Arc::new(InterceptDriver::new(CapabilityProfile::DelegatedUser));
    let bound =
        v2_session::register_v2_driver(&h.ch, WS, &h.con, drv.clone(), Duration::from_secs(5))
            .await
            .unwrap();

    assert!(
        !bound.effective_hello().capabilities.directory.is_usable(),
        "effective_hello must gate directory off when directory.read is absent"
    );
    let sent_caps = drv.configure_calls.lock().unwrap().clone();
    assert_eq!(sent_caps.len(), 1);
    assert!(
        !sent_caps[0].contains(&CapabilityKey::Directory),
        "configure_capabilities must exclude Directory when directory.read is disabled"
    );
    let state = h
        .env
        .store()
        .read(|r| conn_v2::load_state(r, WS, &h.con))
        .unwrap()
        .unwrap();
    assert_eq!(
        state.org_party_id, None,
        "enterprise org must not be synced while directory.read is disabled"
    );
    let synced = v2_session::sync_enterprise_directory_anchor(
        &h.ch,
        WS,
        &h.con,
        &bound,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(synced, 0);
    assert_eq!(drv.inner.directory_self_context_calls(), 0);

    // 2. Re-enable `directory.read`, sync capabilities, and verify mismatched `tenant_key` in
    //    `DirectorySelfContext` is rejected fail-closed AND `person.tenant_key == None` is skipped.
    set_connection_caps(
        h.env.store(),
        &h.con,
        &["msg.receive", "msg.send", DIRECTORY_READ_CAP],
    );
    v2_session::sync_connection_capabilities(&h.ch, WS, &h.con, Duration::from_secs(5))
        .await
        .unwrap();
    assert!(bound.effective_hello().capabilities.directory.is_usable());

    *drv.dir_ctx_override.lock().unwrap() = Some(DirectorySelfContext {
        tenant: TenantInfo::enterprise("other-tenant-evil", "Evil Org"),
        self_profile: OrgMemberProfile {
            department_chain: Vec::new(),
            title: None,
            work_location: None,
            manager_id: None,
            active: true,
        },
        manager_chain: Vec::new(),
        direct_reports: Vec::new(),
    });
    let rejected = v2_session::sync_enterprise_directory_anchor(
        &h.ch,
        WS,
        &h.con,
        &bound,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        rejected, 0,
        "mismatched tenant_key in DirectorySelfContext must be rejected"
    );

    // Now return valid tenant_key, with one colleague omitting `tenant_key: None` -> skipped!
    *drv.dir_ctx_override.lock().unwrap() = Some(DirectorySelfContext {
        tenant: TenantInfo::enterprise("fake-realm-1", "Fake Workspace"),
        self_profile: OrgMemberProfile {
            department_chain: Vec::new(),
            title: Some("Lead".into()),
            work_location: None,
            manager_id: None,
            active: true,
        },
        manager_chain: Vec::new(),
        direct_reports: vec![OrgPersonRecord {
            principal: PrincipalRef::human("u_missing_tenant", "Mystery Person"),
            tenant_key: None,
            department_chain: Vec::new(),
            title: None,
            manager_id: None,
            active: true,
        }],
    });
    let synced_ok = v2_session::sync_enterprise_directory_anchor(
        &h.ch,
        WS,
        &h.con,
        &bound,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        synced_ok, 1,
        "only owner self_profile should count; person with tenant_key=None must be rejected"
    );
    let mystery = h
        .env
        .store()
        .read(|r| Accounts(r).by_handle(WS, "slack_user", "u_missing_tenant"))
        .unwrap();
    assert!(
        mystery.is_none(),
        "person missing tenant_key must not be ingested into enterprise org"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn s4_and_s9_space_avatar_isolates_self_mode_and_coalesces_singleflight() {
    let h = setup(true);
    let drv = Arc::new(InterceptDriver::new(CapabilityProfile::DelegatedUser));
    *drv.download_delay.lock().unwrap() = Some(Duration::from_millis(80));
    *drv.download_payload_override.lock().unwrap() = Some(MediaPayload {
        bytes: TINY_PNG.to_vec(),
        mime: "image/png".into(),
        sha256_hex: sha256_hex(TINY_PNG),
    });
    let _bound =
        v2_session::register_v2_driver(&h.ch, WS, &h.con, drv.clone(), Duration::from_secs(5))
            .await
            .unwrap();

    // Seed a private `mode=self` space owned ONLY by `ME` (while `OTHER` is also a workspace member).
    let space_id = "spc_priv_avatar_1";
    steve_store::testkit::channels::seed_space_with_identity(
        h.env.store(),
        space_id,
        WS,
        "ext_ws",
        Some(h.con.as_str()),
        "dm",
        "ext_priv_chat",
        "Private Self Space",
        1,
        None,
        None,
        Some(h.con.as_str()),
        Some(ME),
    )
    .unwrap();
    h.env
        .store()
        .write(|w| -> steve_store::Result<()> {
            space_v2::update_meta(
                w,
                WS,
                space_id,
                &SpaceV2MetaUpdate {
                    avatar_asset_id: Some("asset_singleflight_unique_1"),
                    native_url: None,
                    external_boundary: ExternalBoundary::InternalOnly,
                    members_complete: true,
                    member_count: Some(1),
                    human_member_count: Some(1),
                    bot_member_count: Some(0),
                    verified_conn: Some(h.con.as_str()),
                },
                steve_types::SpaceEventKind::Data,
                10,
            )?;
            Ok(())
        })
        .unwrap();

    // S4: Other member in the same workspace MUST get 404 NotFound on ME's `mode=self` space avatar.
    let other_viewer = Viewer::bare(WS, OTHER);
    let denied = avatars::fetch_space_avatar(&h.ch, &other_viewer, space_id)
        .await
        .expect_err("other workspace member must not fetch private mode=self space avatar");
    assert_eq!(denied, AvatarError::NotFound);
    assert_eq!(
        drv.download_calls.load(Ordering::SeqCst),
        0,
        "denied viewer must never trigger upstream download_media"
    );

    // S9: 16 concurrent requests by owner ME for the same avatar coalesce via singleflight into
    // ONE upstream `download_media` call (never tripping the 8-slot semaphore `Busy` error).
    let me_viewer = Viewer::bare(WS, ME);
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let ch = h.ch.clone();
        let v = me_viewer.clone();
        tasks.push(tokio::spawn(async move {
            avatars::fetch_space_avatar(&ch, &v, space_id).await
        }));
    }
    for t in tasks {
        let fetched = t
            .await
            .unwrap()
            .expect("coalesced avatar fetch must succeed");
        assert_eq!(fetched.mime, "image/png");
        assert_eq!(fetched.bytes, TINY_PNG);
    }
    assert_eq!(
        drv.download_calls.load(Ordering::SeqCst),
        1,
        "16 concurrent requests for one avatar must coalesce to exactly 1 upstream download"
    );

    // Subsequent fetch hits the in-memory cache with 0 additional upstream calls.
    let cached = avatars::fetch_space_avatar(&h.ch, &me_viewer, space_id)
        .await
        .expect("cached fetch");
    assert_eq!(cached.mime, "image/png");
    assert_eq!(drv.download_calls.load(Ordering::SeqCst), 1);

    // F2 defense-in-depth: mismatched `sha256_hex` from plugin MUST fail closed as InvalidImage.
    let bad_sha_space = "spc_priv_avatar_bad_sha";
    steve_store::testkit::channels::seed_space_with_identity(
        h.env.store(),
        bad_sha_space,
        WS,
        "ext_ws",
        Some(h.con.as_str()),
        "dm",
        "ext_priv_chat_bad_sha",
        "Bad SHA Space",
        1,
        None,
        None,
        Some(h.con.as_str()),
        Some(ME),
    )
    .unwrap();
    h.env
        .store()
        .write(|w| -> steve_store::Result<()> {
            space_v2::update_meta(
                w,
                WS,
                bad_sha_space,
                &SpaceV2MetaUpdate {
                    avatar_asset_id: Some("asset_bad_sha_unique_1"),
                    native_url: None,
                    external_boundary: ExternalBoundary::InternalOnly,
                    members_complete: true,
                    member_count: Some(1),
                    human_member_count: Some(1),
                    bot_member_count: Some(0),
                    verified_conn: Some(h.con.as_str()),
                },
                steve_types::SpaceEventKind::Data,
                11,
            )?;
            Ok(())
        })
        .unwrap();
    *drv.download_payload_override.lock().unwrap() = Some(MediaPayload {
        bytes: TINY_PNG.to_vec(),
        mime: "image/png".into(),
        sha256_hex: "ff".repeat(32),
    });
    let sha_err = avatars::fetch_space_avatar(&h.ch, &me_viewer, bad_sha_space)
        .await
        .expect_err("tampered sha256_hex must be rejected");
    assert_eq!(sha_err, AvatarError::InvalidImage);

    // Even after the avatar is cached, OTHER STILL gets 404 NotFound (visibility checked before cache!).
    let still_denied = avatars::fetch_space_avatar(&h.ch, &other_viewer, space_id)
        .await
        .expect_err("cache must not bypass mode=self visibility check");
    assert_eq!(still_denied, AvatarError::NotFound);
}

#[tokio::test(flavor = "multi_thread")]
async fn s6_auth_required_survives_ack_failure_and_terminal_errors_stop_loop() {
    let h = setup(true);
    let drv = Arc::new(InterceptDriver::new(CapabilityProfile::FullBot));
    drv.fail_ack.store(true, Ordering::SeqCst);
    let now = TimestampMs::now_utc();
    *drv.subscribe_batches.lock().unwrap() = Some(vec![InboundBatch {
        subscription: SubscriptionId::from("sub_intercept"),
        seq: 1,
        cursor: SyncCursor::from("cur_auth_1"),
        events: vec![InboundEnvelope {
            event_id: EventId::from("ev_auth_req"),
            cursor: None,
            occurred_at: now,
            time_precision_ms: 1_000,
            received_at: now,
            payload: InboundEvent::AuthStateChanged(AuthStateEvent {
                auth_state: AuthState::AuthRequired,
                write_policy: steve_channel_api::WritePolicy::Forbidden,
                reason_code: Some("token_revoked".into()),
            }),
        }],
    }]);

    let cfg = V2SessionConfig {
        reconnect_base: Duration::from_millis(10),
        reconnect_max: Duration::from_millis(20),
        call_timeout: Duration::from_secs(2),
        ..V2SessionConfig::default()
    };
    let cancel = CancellationToken::new();
    let err = v2_session::run_v2_session(
        h.ch.clone(),
        WS.to_owned(),
        h.con.clone(),
        drv.clone(),
        cfg,
        cancel.clone(),
    )
    .await
    .expect_err("AuthStateChanged(AuthRequired) must return AuthRevoked even when ack fails");
    assert!(
        matches!(err, V2SessionError::AuthRevoked { .. }),
        "expected AuthRevoked, got {err:?}"
    );

    // Terminal subscribe errors (`AuthExpired`, `AccountChanged`) must stop immediately without
    // infinite retry loop.
    for code in [
        ChannelErrorCode::AuthExpired,
        ChannelErrorCode::AccountChanged,
    ] {
        let d2 = Arc::new(InterceptDriver::new(CapabilityProfile::FullBot));
        *d2.subscribe_override_err.lock().unwrap() = Some(ChannelError::simple(
            code,
            RetryDirective::Never,
            ErrorScope::Connection,
        ));
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            v2_session::run_v2_session(
                h.ch.clone(),
                WS.to_owned(),
                h.con.clone(),
                d2,
                cfg,
                CancellationToken::new(),
            ),
        )
        .await
        .expect("terminal subscribe error must exit promptly without infinite loop");
        assert!(res.is_err(), "{code:?} must terminate session");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn s6_backfill_gap_honors_cancel_and_stops_on_duplicate_next_page_token() {
    let h = setup(true);
    let drv = Arc::new(InterceptDriver::new(CapabilityProfile::FullBot));
    drv.history_duplicate_token.store(true, Ordering::SeqCst);
    let bound =
        v2_session::register_v2_driver(&h.ch, WS, &h.con, drv.clone(), Duration::from_secs(5))
            .await
            .unwrap();

    let now = TimestampMs::now_utc();
    let gap = StreamGapEvent {
        reason: StreamGapReason::UpstreamReconnect,
        affected_spaces: GapScope::List {
            spaces: vec![RemoteSpaceId::from("sp_loop")],
        },
        from_ms: TimestampMs::new(now.as_i64() - 60_000),
        to_ms: now,
    };
    let cfg = V2SessionConfig {
        gap_max_pages: 5,
        call_timeout: Duration::from_secs(2),
        ..V2SessionConfig::default()
    };

    // Duplicate `next_page_token` must break after page 2 (first sees "stuck_tok_same", second
    // repeats "stuck_tok_same") instead of spinning through all 5 pages.
    let _ = v2_session::backfill_gap_cancellable(
        &h.ch,
        WS,
        &h.con,
        &bound,
        &gap,
        cfg,
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(
        drv.history_calls.load(Ordering::SeqCst),
        2,
        "duplicate next_page_token must stop backfill on repeat"
    );

    // Cancellation must abort slow `list_history` promptly.
    drv.history_calls.store(0, Ordering::SeqCst);
    *drv.history_delay.lock().unwrap() = Some(Duration::from_secs(10));
    let cancel = CancellationToken::new();
    let cancel_bg = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_bg.cancel();
    });
    let started = std::time::Instant::now();
    let _ =
        v2_session::backfill_gap_cancellable(&h.ch, WS, &h.con, &bound, &gap, cfg, &cancel).await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "backfill_gap_cancellable must exit promptly on cancel"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn s6_cursor_too_old_clears_stale_cursor_and_membership_verification() {
    let h = setup(true);
    let drv = Arc::new(InterceptDriver::new(CapabilityProfile::FullBot));
    // Seed a stale cursor and a verified group space on this connection.
    h.env
        .store()
        .write(|w| -> steve_store::Result<()> {
            channel_positions::save_external_token(
                w,
                WS,
                &h.con,
                V2_CURSOR_CONTAINER,
                "stale_expired_cursor",
                10,
            )?;
            Ok(())
        })
        .unwrap();
    steve_store::testkit::channels::seed_space_with_identity(
        h.env.store(),
        "spc_verified_group",
        WS,
        "ext_ws",
        Some(h.con.as_str()),
        "group",
        "ext_grp_1",
        "Verified Group",
        2,
        Some(h.con.as_str()),
        Some(100),
        None,
        None,
    )
    .unwrap();

    // First subscribe(Resume) returns CursorTooOld; fallback subscribe(Now) returns AuthRevoked so
    // the session exits cleanly right after clearing the stale cursor & membership verification.
    *drv.subscribe_override_err.lock().unwrap() = Some(ChannelError::simple(
        ChannelErrorCode::CursorTooOld,
        RetryDirective::Never,
        ErrorScope::Connection,
    ));
    let now = TimestampMs::now_utc();
    *drv.subscribe_batches.lock().unwrap() = Some(vec![InboundBatch {
        subscription: SubscriptionId::from("sub_intercept"),
        seq: 1,
        cursor: SyncCursor::from(""),
        events: vec![InboundEnvelope {
            event_id: EventId::from("ev_stop"),
            cursor: None,
            occurred_at: now,
            time_precision_ms: 1_000,
            received_at: now,
            payload: InboundEvent::AuthStateChanged(AuthStateEvent {
                auth_state: AuthState::AuthRequired,
                write_policy: steve_channel_api::WritePolicy::Forbidden,
                reason_code: None,
            }),
        }],
    }]);

    let cfg = V2SessionConfig {
        reconnect_base: Duration::from_millis(10),
        reconnect_max: Duration::from_millis(20),
        call_timeout: Duration::from_secs(2),
        ..V2SessionConfig::default()
    };
    let _ = v2_session::run_v2_session(
        h.ch.clone(),
        WS.to_owned(),
        h.con.clone(),
        drv,
        cfg,
        CancellationToken::new(),
    )
    .await;

    h.env
        .store()
        .read(|r| -> steve_store::Result<()> {
            let cur = channel_positions::external_token(r, &h.con, V2_CURSOR_CONTAINER)?;
            assert_eq!(
                cur.as_deref(),
                Some(""),
                "expired cursor must be cleared after CursorTooOld"
            );
            let sp = steve_store::channel_spaces::rows::get(r, "spc_verified_group")?.unwrap();
            assert_eq!(
                sp.membership_verified_conn, None,
                "membership_verified_conn must be cleared on CursorTooOld"
            );
            assert_eq!(
                sp.membership_verified_at, None,
                "membership_verified_at must be cleared on CursorTooOld"
            );
            Ok(())
        })
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn b8_recoverable_inbound_error_does_not_advance_cursor_or_ack_and_invalid_dead_letters() {
    let h = setup(true);
    let drv = Arc::new(InterceptDriver::new(CapabilityProfile::FullBot));
    let now = TimestampMs::now_utc();
    let msg_batch = InboundBatch {
        subscription: SubscriptionId::from("sub_intercept"),
        seq: 7,
        cursor: SyncCursor::from("cur_b8_recovered"),
        events: vec![InboundEnvelope {
            event_id: EventId::from("ev_msg_1"),
            cursor: Some(SyncCursor::from("cur_msg_1")),
            occurred_at: now,
            time_precision_ms: 1_000,
            received_at: now,
            payload: InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator {
                    space_id: RemoteSpaceId::from("sp_b8"),
                    source_id: None,
                    platform_id: Some(PlatformMessageId::from("pm_b8_1")),
                },
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("u_sender", "Sender"),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("hello b8"),
                created_at: now,
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: Vec::new(),
                deleted: None,
            }),
        }],
    };
    // Unrecoverable malformed envelope (empty space_id -> ApiError::Invalid) must dead-letter
    // without blocking cursor progression or ack.
    let malformed_batch = InboundBatch {
        subscription: SubscriptionId::from("sub_intercept"),
        seq: 8,
        cursor: SyncCursor::from("cur_b8_after_dead_letter"),
        events: vec![InboundEnvelope {
            event_id: EventId::from("ev_malformed_1"),
            cursor: Some(SyncCursor::from("cur_bad_1")),
            occurred_at: now,
            time_precision_ms: 1_000,
            received_at: now,
            payload: InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator {
                    space_id: RemoteSpaceId::from(""),
                    source_id: None,
                    platform_id: Some(PlatformMessageId::from("pm_bad_1")),
                },
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("u_sender", "Sender"),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("malformed"),
                created_at: now,
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: Vec::new(),
                deleted: None,
            }),
        }],
    };

    // Inject a transient storage write failure so round 1 hits a real recoverable ApiError::Internal.
    steve_store::testkit::channels::seed::messages::fail_inbound_message_writes(h.env.store())
        .unwrap();

    // Round 1 delivers `msg_batch` while the fault trigger is active; round 2 (after reconnect)
    // asserts neither cursor nor ack advanced on round 1, removes the fault trigger, and replays
    // `msg_batch` followed by `malformed_batch`.
    {
        let mut rounds = drv.subscribe_rounds.lock().unwrap();
        rounds.push_back(vec![msg_batch.clone()]);
        rounds.push_back(vec![msg_batch, malformed_batch]);
    }

    let store_check = h.env.store().clone();
    let con_check = h.con.clone();
    let drv_check = Arc::clone(&drv);
    let verified_unacked_before_replay = Arc::new(AtomicBool::new(false));
    let verified_flag = Arc::clone(&verified_unacked_before_replay);
    let cancel = CancellationToken::new();
    let cancel_after_replay = cancel.clone();

    *drv.on_second_subscribe.lock().unwrap() = Some(Box::new(move || {
        // Before replaying, verify the recoverable failure persisted NO cursor and sent NO ack!
        let cur = store_check
            .read(|r| channel_positions::external_token(r, &con_check, V2_CURSOR_CONTAINER))
            .unwrap();
        assert_eq!(
            cur, None,
            "recoverable inbound error MUST NOT persist batch cursor"
        );
        assert!(
            drv_check.acked_seqs.lock().unwrap().is_empty(),
            "recoverable inbound error MUST NOT ack failed batch"
        );
        verified_flag.store(true, Ordering::SeqCst);

        // Clear the transient storage fault so the replayed batch succeeds.
        steve_store::testkit::channels::seed::messages::clear_inbound_message_write_fault(
            &store_check,
        )
        .unwrap();
    }));

    // Wait briefly after replay completes before cancelling.
    let drv_poll = Arc::clone(&drv);
    tokio::spawn(async move {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if drv_poll.acked_seqs.lock().unwrap().len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        cancel_after_replay.cancel();
    });

    let cfg = V2SessionConfig {
        reconnect_base: Duration::from_millis(20),
        reconnect_max: Duration::from_millis(40),
        call_timeout: Duration::from_secs(2),
        ..V2SessionConfig::default()
    };
    let _ = v2_session::run_v2_session(
        h.ch.clone(),
        WS.to_owned(),
        h.con.clone(),
        drv.clone(),
        cfg,
        cancel,
    )
    .await;

    assert!(
        verified_unacked_before_replay.load(Ordering::SeqCst),
        "session must reconnect and replay after recoverable inbound failure"
    );
    assert_eq!(
        *drv.acked_seqs.lock().unwrap(),
        vec![7, 8],
        "seq 7 must be acked after replay recovery and seq 8 dead-lettered cleanly"
    );
    let cur = h
        .env
        .store()
        .read(|r| channel_positions::external_token(r, &h.con, V2_CURSOR_CONTAINER))
        .unwrap();
    assert_eq!(cur.as_deref(), Some("cur_b8_after_dead_letter"));
    let stored_msgs =
        steve_store::testkit::channels::count_messages_by_external_id(h.env.store(), "pm_b8_1")
            .unwrap();
    assert_eq!(
        stored_msgs, 1,
        "replayed message must be durably stored once fault clears"
    );
    let _ = json!({});
}
