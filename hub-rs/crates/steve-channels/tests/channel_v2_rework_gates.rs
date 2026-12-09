//! Regression tests covering Lane C rework blockers & invariants for PR #788:
//! - B3: proactive outbox lease-guarded recovery, atomic `claim_due`, `close_bot_turn` failure
//!   fallback to durable outbox, and rate-limited terminal delivery retry without dropping.
//! - B4 + store-web S2: `#807` audience completeness fail-closed invariants across `SpaceUpdated`,
//!   `MembershipChanged`, `sync_space_members_v2`, `space_v2::update_meta(..., verified_conn: None)`,
//!   disconnected v2 spaces, and `ExternalBoundary::Unknown` conversation gating.
//! - B5 + S9: unified outbound write gates (`WritePolicy::Forbidden`, `AuthState != Ready`,
//!   `AuthStateChanged` config sync, Hub `msg.send` / `msg.send_as_user` caps, `write_blocks`,
//!   `Attention::Blocked`, `ReplyAsYou::Off`, audience-aware `Disclosure`, `close_bot_turn` block
//!   without leaking body text).
//! - S7: `PendingApproval` TTL expiry + sweep, `PendingHumanInput` timeout settlement, repeated
//!   unnamed `WorkLiveEvent::SteveTool` distinct activities, `WorkLiveEvent::SteveDraft` rewrite
//!   emitting `AnswerCommitted`, `inbound_v2::collect_attachments` (Audio/Video/Sticker + safe
//!   `CardAction::Link`), pre-deleted `MessageCreated`, and `thread_append` missing-anchor /
//!   stage-scoped dedup / chunk-2 `ThreadTarget::Existing` invariants.

#[path = "support/digest_env.rs"]
mod digest_env;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use digest_env::TestEnv;
use steve_channel_api::{
    AckBatchReq, ActorOrigin, ApprovalDecisionKind, ApprovalOutcome, AssetId, AttachmentRef,
    AuthState, AuthStateEvent, CardAction, CardHeader, CardTone, ChannelDriver, ChannelError,
    ChannelErrorCode, ChannelHello, CloseTurnReq, ConfigureCapabilitiesReq, ContentBlock,
    DeleteMessageReq, DeleteReason, DepartmentListPage, DepartmentListReq, DepartmentMembersReq,
    DirectoryLookupReq, DirectoryLookupRes, DirectorySearchReq, DirectorySelfContext,
    DisconnectReq, DisconnectRes, DriverHealth, EditMessageReq, EditReceipt, ErrorScope, EventId,
    ExpandForwardReq, ExternalBoundary, ForwardedBundle, GetMessagesReq, HistoryPage, HistoryReq,
    HumanInputOption, HumanInputOutcome, HumanInputQuestion, IdempotencyKey, InboundBatch,
    InboundEnvelope, InboundEvent, InteractionAck, InteractionAction, InteractionEvent,
    InteractionId, MarkReadReq, MediaDownloadReq, MediaKind, MediaPayload, MediaUploadReq,
    MediaUploadRes, MemberListPage, MemberListReq, MemberRole, MembershipChangeKind,
    MembershipEvent, MessageContent, MessageCreatedEvent, MessageDeletedInfo, MessageLocator,
    MessageReceipt, NoticeCode, OpenDirectSpaceReq, OpenTurnReq, OrgPersonPage, OutboundTarget,
    PlatformMessageId, PrincipalId, PrincipalRef, ProactiveNotifyKind, ProactiveNotifyReq,
    ProfileCallReq, ProfileCallRes, ProfileLookupReq, ProfileLookupRes, PromptApprovalReq,
    PromptHumanInputReq, PromptRequestId, ReactionReceipt, ReactionReq, RemoteSpaceId,
    RetryDirective, SearchReq, SemanticCard, SendMessageReq, SettleApprovalReq,
    SettleHumanInputReq, SpaceChangeKind, SpaceKind as V2SpaceKind, SpaceListPage, SpaceListReq,
    SpaceMember, SpaceMetadata, SpaceUpdatedEvent, SubscribeReq, SubscribeRes, ThreadHistoryReq,
    ThreadId, ThreadTarget, TimestampMs, TurnEvent, TurnEventReq, TurnHandle, TurnId, TurnReceipt,
    TurnTerminalStatus, TypingReq, WritePolicy,
};
use steve_channels::Channels;
use steve_channels::conversations::{Thread, Turn};
use steve_channels::disclosure::{AudienceScope, evaluate_space_audience};
use steve_channels::drivers::DriverRegistry;
use steve_channels::fake::channel::FakeChannel;
use steve_channels::fake::v2::{
    CapabilityProfile, DEFAULT_DIRECT_SPACE, DEFAULT_GROUP_SPACE, DEFAULT_OWNER_ID,
    DEFAULT_PEER_ID, FakeChannelDriver,
};
use steve_channels::inbound_v2::{self, InboundV2Outcome};
use steve_channels::live_turn::{
    APPROVAL_PROMPT_TTL_MS, BotPlacementPolicy, CloseBotTurnParams, HandledInteraction,
    LiveTurnBridge, OpenBotTurnParams, SendApprovalParams, SendHumanInputParams,
};
use steve_channels::outbound_v2::{
    OutboundAttribution, OutboundBody, OutboundIntent, WriteGateCx, WriteGatePath,
    WriteGateRequirement, enforce_write_gate, parse_markdown_blocks, send_intent,
};
use steve_channels::proactive_outbox::{
    handle_bot_item_event, recover_on_startup, retry_pending_terminal_bindings,
};
use steve_channels::thread_append::{
    ThreadAppendCoordinator, ThreadAppendNode, ThreadAppendOutcome, ThreadAppendPolicy,
    ThreadAppendStartParams,
};
use steve_channels::v2_session;
use steve_flow::testkit::FakeCore;
use steve_flow::{FlowSetup, LinearExecutor};
use steve_modules::accounts::connections::{self, BlockScope, Connections, ConnectionsConfig};
use steve_modules::testkit::{ME, OTHER, WS, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_store::channel_message_repo::ingress::{self, NewInbound};
use steve_store::channel_proactive_outbox::{
    self as outbox_repo, AdmitProactiveNotify, PROACTIVE_INFLIGHT_LEASE_MS, ProactiveOutboxPolicy,
    ProactiveOutboxStatus,
};
use steve_store::channel_spaces::preferences::{self as space_prefs, Preference};
use steve_store::channel_spaces::{self, registration, v2 as space_v2};
use steve_store::channel_task_bindings::{
    self as bindings_repo, BindTaskChannel, TaskReportingMode, TaskStage,
};
use steve_store::{LifecycleWrite, NewItem, Store, StoreError, lifecycle_write_in};
use steve_types::{ItemPhase, MessageId, WorkLiveEvent, WorkspaceId};
use tempfile::TempDir;

#[derive(Default)]
struct CapturingThread {
    turns: Mutex<Vec<Turn>>,
}

impl CapturingThread {
    fn turns(&self) -> Vec<Turn> {
        self.turns.lock().unwrap().clone()
    }
}

impl Thread for CapturingThread {
    fn say(
        &self,
        _ws: &str,
        turn: Turn,
    ) -> Result<steve_channels::conversations::SayReceipt, String> {
        self.turns.lock().unwrap().push(turn);
        Ok(steve_channels::conversations::SayReceipt::accepted(
            format!("m_turn_{}", self.turns.lock().unwrap().len()),
        ))
    }
}

struct GateHarness {
    env: TestEnv,
    _keys: TempDir,
    ch: Channels,
    thread: Arc<CapturingThread>,
    bot_con: String,
    own_con: String,
}

fn setup_harness() -> GateHarness {
    let core = Arc::new(FakeCore::default());
    let flow_setup = FlowSetup::new(core);
    let env = TestEnv::new(|r| {
        flow_setup.register(r);
        connections::register(r);
    });
    env.gateway.script("", r#"{"verdict":"safe","why":"ok"}"#);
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
    let thread = Arc::new(CapturingThread::default());
    let ch = Channels::builder(env.modules.clone(), conns, Arc::new(flow))
        .adapter(fake)
        .thread(thread.clone())
        .build();
    let (bot_con, _) =
        FakeChannel::seed_bot_connection(env.store(), &caller(WS, ME), "bot_gate_1", "Gate Bot")
            .expect("bot conn");
    let (own_con, _) =
        FakeChannel::seed_connection(env.store(), &caller(WS, ME), Some("u_owner_gate"))
            .expect("own conn");
    GateHarness {
        env,
        _keys: keys,
        ch,
        thread,
        bot_con,
        own_con,
    }
}

fn env_of(id: &str, now: i64, payload: InboundEvent) -> InboundEnvelope {
    InboundEnvelope {
        event_id: EventId::new(id),
        cursor: None,
        occurred_at: TimestampMs::new(now),
        time_precision_ms: 1,
        received_at: TimestampMs::new(now),
        payload,
    }
}

fn seed_space_and_msg(
    store: &Store,
    conn_id: &str,
    remote_space: &str,
    ext_msg_id: &str,
    now_ms: i64,
) -> (String, String) {
    store
        .write(|w| {
            registration::create(
                w,
                &registration::Space {
                    ws: WS,
                    system: FakeChannel::SYSTEM,
                    connection: conn_id,
                    kind: "group",
                    external: remote_space,
                    name: "Rework Gate Space",
                    member_count: 3,
                    bot_count: Some(1),
                    membership_verified_conn: None,
                    has_external: false,
                    disclosure: "internal",
                    participation_mode: steve_types::ParticipationMode::Active,
                    platform: Some("example"),
                    now: now_ms,
                },
            )?;
            let sp = channel_spaces::rows::by_chat(w, WS, remote_space)?
                .into_iter()
                .find(|s| s.connection_id == conn_id)
                .expect("space row");
            let empty = serde_json::json!([]);
            let mid = ingress::insert(
                w,
                &NewInbound {
                    ws: WS,
                    space_id: &sp.id,
                    external_id: ext_msg_id,
                    thread_key: None,
                    reply_to: None,
                    root_id: None,
                    sender_account_id: None,
                    sender_party_id: None,
                    text: "trigger text",
                    attachments: &empty,
                    mentions: &empty,
                    created: now_ms,
                    content_key: None,
                    fallback_from: None,
                    history: None,
                    seen_by: 1,
                },
            )?
            .expect("trigger msg");
            Ok::<_, StoreError>((sp.id, mid))
        })
        .expect("seed space")
}

fn ensure_fake_account(
    w: &mut steve_store::W<'_>,
    party_id: &str,
    external_user_id: &str,
    display_name: &str,
) -> steve_store::Result<String> {
    let handle = format!("fake-realm-1:id:{external_user_id}");
    if let Some(id) = steve_store::Accounts(w).by_handle(WS, FakeChannel::SYSTEM, &handle)? {
        return Ok(id);
    }
    Ok(steve_store::Accounts(w)
        .insert(
            WS,
            &steve_store::account_rows::NewAccount {
                system_id: FakeChannel::SYSTEM.into(),
                family: "im".into(),
                party_id: party_id.to_owned(),
                kind: "user".into(),
                handle,
                handle_display: display_name.to_owned(),
                display_name: display_name.to_owned(),
                verified: true,
                confidence: 1.0,
                source: "test".into(),
                source_label: "test".into(),
            },
        )?
        .id)
}

fn seed_private_dm_space_and_msg(
    store: &Store,
    conn_id: &str,
    remote_space: &str,
    ext_msg_id: &str,
    now_ms: i64,
) -> (String, String) {
    store
        .write(|w| {
            let me_party = steve_store::Contacts::new(w)
                .me(WS, ME)?
                .expect("owner me party");
            let owner_acc_id = ensure_fake_account(w, &me_party.id, DEFAULT_OWNER_ID, "Owner")?;
            registration::create(
                w,
                &registration::Space {
                    ws: WS,
                    system: FakeChannel::SYSTEM,
                    connection: conn_id,
                    kind: "dm",
                    external: remote_space,
                    name: "Owner Private DM",
                    member_count: 1,
                    bot_count: Some(1),
                    membership_verified_conn: Some(conn_id),
                    has_external: false,
                    disclosure: "private",
                    participation_mode: steve_types::ParticipationMode::Active,
                    platform: Some("example"),
                    now: now_ms,
                },
            )?;
            let sp = channel_spaces::rows::by_chat(w, WS, remote_space)?
                .into_iter()
                .find(|s| s.connection_id == conn_id)
                .expect("private DM space row");
            channel_spaces::members::add(w, WS, &sp.id, &owner_acc_id, "member", now_ms)?;
            space_v2::update_meta(
                w,
                WS,
                &sp.id,
                &space_v2::SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    external_boundary: ExternalBoundary::InternalOnly,
                    members_complete: true,
                    member_count: Some(1),
                    human_member_count: Some(1),
                    bot_member_count: Some(1),
                    verified_conn: Some(conn_id),
                },
                steve_types::SpaceEventKind::Data,
                now_ms,
            )?;
            let empty = serde_json::json!([]);
            let mid = ingress::insert(
                w,
                &NewInbound {
                    ws: WS,
                    space_id: &sp.id,
                    external_id: ext_msg_id,
                    thread_key: None,
                    reply_to: None,
                    root_id: None,
                    sender_account_id: None,
                    sender_party_id: None,
                    text: "trigger text",
                    attachments: &empty,
                    mentions: &empty,
                    created: now_ms,
                    content_key: None,
                    fallback_from: None,
                    history: None,
                    seen_by: 1,
                },
            )?
            .expect("trigger msg");
            Ok::<_, StoreError>((sp.id, mid))
        })
        .expect("seed private dm space")
}

/// B3: inflight lease timeout prevents stealing fresh rows, reclaims expired leases,
/// atomic `claim_due` prevents double-claim, failed `close_bot_turn` falls back to durable outbox,
/// and rate-limited terminal delivery releases its claim so retry succeeds without dropping.
#[tokio::test]
async fn b3_proactive_outbox_lease_recovery_atomic_claim_and_terminal_fallback() {
    let h = setup_harness();
    let store = h.env.store();
    let now = h.ch.now();
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let trig_loc = fake.inject_message(
        DEFAULT_DIRECT_SPACE,
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("trigger text"),
        None,
        None,
    );
    let trig_ext = trig_loc
        .platform_id
        .as_ref()
        .expect("platform_id")
        .as_str()
        .to_owned();
    let (space_id, msg_id) =
        seed_private_dm_space_and_msg(store, &h.bot_con, DEFAULT_DIRECT_SPACE, &trig_ext, now);
    let policy = ProactiveOutboxPolicy::default();

    // 1. Admit a row, claim it once (moves to inflight), verify second claim returns empty,
    //    verify fresh inflight row is NOT reclaimed by `recover_on_startup`, and expired lease IS reclaimed.
    store
        .write(|w| {
            outbox_repo::admit(
                w,
                &AdmitProactiveNotify {
                    id: "po_lease_1",
                    workspace_id: WS,
                    connection_id: &h.bot_con,
                    space_id: &space_id,
                    task_id: None,
                    thread_key: None,
                    reply_to_message_id: Some(&msg_id),
                    requester_principal_id: Some(DEFAULT_PEER_ID),
                    requester_name: Some("Ada"),
                    kind: ProactiveNotifyKind::Completion,
                    summary: "Task done",
                    mention_requester: true,
                    idempotency_key: "b3-lease-1",
                    now_ms: now,
                },
                policy,
            )
        })
        .expect("admit");

    let first_claim = store
        .write(|w| outbox_repo::claim_due(w, now, 10))
        .expect("claim 1");
    assert_eq!(first_claim.len(), 1);
    let second_claim = store
        .write(|w| outbox_repo::claim_due(w, now, 10))
        .expect("claim 2");
    assert!(
        second_claim.is_empty(),
        "already-inflight row must not double-claim"
    );

    // Still within PROACTIVE_INFLIGHT_LEASE_MS -> must NOT steal from another worker!
    let (requeued_early, expired_early) =
        recover_on_startup(store, now + PROACTIVE_INFLIGHT_LEASE_MS - 1_000)
            .expect("early recover");
    assert_eq!((requeued_early, expired_early), (0, 0));
    let still_inflight = store
        .read(|r| outbox_repo::get(r, "po_lease_1"))
        .unwrap()
        .unwrap();
    assert_eq!(still_inflight.status, ProactiveOutboxStatus::Inflight);

    // Past PROACTIVE_INFLIGHT_LEASE_MS (still within 15m TTL) -> reclaimed back to pending!
    let (requeued_late, _) =
        recover_on_startup(store, now + PROACTIVE_INFLIGHT_LEASE_MS + 1_000).expect("late recover");
    assert_eq!(requeued_late, 1);
    let back_pending = store
        .read(|r| outbox_repo::get(r, "po_lease_1"))
        .unwrap()
        .unwrap();
    assert_eq!(back_pending.status, ProactiveOutboxStatus::Pending);

    // 2. When `handle_bot_terminal` encounters a `close_bot_turn` failure, it must fall back to
    //    durable outbox admission rather than silently dropping the terminal summary!
    let hello = fake.hello().await.unwrap();
    let bound = h.ch.drivers().register(&h.bot_con, fake.clone(), hello);

    let item = store
        .items()
        .create(
            WS,
            &NewItem {
                title: "B3 Fallback Item".into(),
                goal: "Test terminal fallback".into(),
                bot_id: String::new(),
                project_id: None,
                kind: None,
                phase: Some(ItemPhase::Active),
                source: None,
                parent: None,
                tags: Vec::new(),
                requested_by: None,
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member { id: "me".into() },
                },
            },
        )
        .unwrap()
        .unwrap();
    store
        .write(|w| {
            bindings_repo::bind(
                w,
                &BindTaskChannel {
                    task_id: &item.id,
                    workspace_id: WS,
                    connection_id: &h.bot_con,
                    space_id: &space_id,
                    thread_key: None,
                    root_message_id: Some(&msg_id),
                    status_message_id: None,
                    reporting_mode: TaskReportingMode::LiveTurn,
                    requester_principal_id: Some(DEFAULT_PEER_ID),
                    requester_name: Some("Ada"),
                    now_ms: now,
                },
            )
        })
        .unwrap();

    // Open a live turn bound to the item, then force `turns.close` to fail (simulate transient
    // write error) while marking the item finished.
    let turn_id = TurnId::new("b3_turn_fail_close");
    h.ch.live_turns()
        .open_bot_turn(
            &bound,
            Some(store),
            OpenBotTurnParams {
                turn_id: turn_id.clone(),
                idempotency_key: IdempotencyKey::new("b3-open-1"),
                workspace_id: WS.into(),
                connection_id: h.bot_con.clone(),
                hub_space_id: space_id.clone(),
                remote_space_id: RemoteSpaceId::new(DEFAULT_DIRECT_SPACE),
                space_kind: V2SpaceKind::Direct,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: Some(msg_id.clone()),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                owner_principal_ids: vec![],
                task_id: Some(item.id.clone()),
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: None,
            },
            now,
        )
        .await
        .unwrap();

    // Finish the item with a real `accept` decision (internal `closed_reason` is ignored).
    store
        .decisions()
        .create(&steve_store::NewDecision {
            workspace_id: WS.to_owned(),
            kind: "accept".to_owned(),
            subject_type: "item".to_owned(),
            subject_id: item.id.clone(),
            item_id: Some(item.id.clone()),
            session_id: None,
            question: "交付验收".to_owned(),
            question_template: None,
            draft: Some("Final summary preserved via outbox fallback".into()),
            options: None,
            requested_by: "steve".to_owned(),
            source: None,
            wait: None,
            card: None,
        })
        .unwrap();
    store
        .write(|w| {
            lifecycle_write_in(
                w,
                &item.id,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: 1,
                    delivery_revision: 1,
                    outcome: Some("completed".into()),
                    acceptance: None,
                    closing: None,
                    closed_at: Some(now + 500),
                    closed_reason: Some("owner_finished".into()),
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    // Test rate-limited admission: with `rate_limit_count = 0`, admission returns RateLimited ->
    // terminal claim MUST be released so a later retry succeeds!
    let zero_rate = ProactiveOutboxPolicy {
        rate_limit_count: 0,
        ..policy
    };
    // Fail both turns.close AND plain fallback send_intent so `close_bot_turn` returns Err
    // and `handle_bot_terminal` enters the durable outbox path.
    fake.set_auth_and_write_policy(AuthState::AuthRequired, WritePolicy::Allowed, None);
    let bound_expired = h.ch.drivers().get(&h.bot_con).unwrap();
    bound_expired.update_auth_and_write_policy(AuthState::AuthRequired, WritePolicy::Allowed);
    let handled_rl = handle_bot_item_event(
        store,
        h.ch.drivers(),
        h.ch.live_turns(),
        WS,
        &item.id,
        zero_rate,
        now + 1_000,
    )
    .await
    .unwrap();
    assert!(
        !handled_rl,
        "rate-limited terminal admission must return false"
    );
    let binding_after_rl = store
        .read(|r| bindings_repo::get(r, WS, &item.id))
        .unwrap()
        .unwrap();
    assert!(
        binding_after_rl.active && !binding_after_rl.terminal_delivered,
        "terminal claim must be released on RateLimited so binding stays retryable"
    );

    // Restore auth + normal rate limit and run `retry_pending_terminal_bindings`: delivers once!
    fake.set_auth_and_write_policy(AuthState::Ready, WritePolicy::Allowed, None);
    bound_expired.update_auth_and_write_policy(AuthState::Ready, WritePolicy::Allowed);
    let retried = retry_pending_terminal_bindings(&h.ch, policy, now + 2_000).await;
    assert_eq!(
        retried, 1,
        "deferred terminal binding must deliver on retry"
    );
    let row = store
        .read(|r| {
            outbox_repo::get_by_idempotency_key(r, &format!("item-term:{}:completed", item.id))
        })
        .unwrap();
    assert_eq!(
        fake.proactive_notifies().len(),
        1,
        "expected proactive notify delivered; outbox row={row:?}, live_turn={:?}",
        fake.live_turn(&turn_id)
    );
    assert!(
        fake.proactive_notifies()[0]
            .0
            .summary
            .contains("Final summary preserved")
    );
}

/// B4 + store-web S2: #807 audience completeness fail-closed invariants across `SpaceUpdated`,
/// `MembershipChanged`, `sync_space_members_v2`, `update_meta(..., verified_conn: None)`,
/// disconnected v2 spaces, and `conversations::converse` `ExternalBoundary::Unknown` gating.
#[tokio::test]
async fn b4_audience_completeness_fail_closed_and_store_web_s2_verified_clear() {
    let h = setup_harness();
    let store = h.env.store();
    let now = h.ch.now();

    let driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let remote_space = RemoteSpaceId::new("oc_b4_group");
    driver.upsert_space(
        SpaceMetadata {
            space_id: remote_space.clone(),
            kind: V2SpaceKind::Group,
            name: "Internal Eng".into(),
            topic: None,
            avatar_url: None,
            avatar_asset_id: None,
            member_count: Some(3),
            human_member_count: Some(2),
            bot_member_count: Some(1),
            external_boundary: ExternalBoundary::InternalOnly,
            shared_space_key: None,
            archived: false,
            native_url: None,
        },
        vec![
            SpaceMember {
                principal: PrincipalRef::human("u_owner_b4", "Owner"),
                role: MemberRole::Owner,
                joined_at: None,
            },
            SpaceMember {
                principal: PrincipalRef::human("u_peer_b4", "Peer"),
                role: MemberRole::Member,
                joined_at: None,
            },
        ],
        true,
    );
    let bound = v2_session::register_v2_driver(
        &h.ch,
        WS,
        &h.bot_con,
        driver.clone(),
        Duration::from_secs(5),
    )
    .await
    .expect("register bot driver");

    // 1. Joined event triggers full member sync (`sync_space_members_v2`), marking
    //    `members_complete = true` and recording `membership_verified_conn`.
    let out = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_b4_join",
            now,
            InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: remote_space.clone(),
                change: SpaceChangeKind::Joined,
                metadata: Some(SpaceMetadata {
                    space_id: remote_space.clone(),
                    kind: V2SpaceKind::Group,
                    name: "Internal Eng".into(),
                    topic: None,
                    avatar_url: None,
                    avatar_asset_id: None,
                    member_count: Some(3),
                    human_member_count: Some(2),
                    bot_member_count: Some(1),
                    external_boundary: ExternalBoundary::InternalOnly,
                    shared_space_key: None,
                    archived: false,
                    native_url: None,
                }),
            }),
        ),
    )
    .await
    .expect("joined");
    let InboundV2Outcome::SpaceSynced { space_id } = out else {
        panic!("expected SpaceSynced, got {out:?}");
    };

    // Explicitly run `sync_space_members_v2` to verify complete member snapshot sets flags.
    let synced =
        h.ch.sync_space_members_v2(WS, &h.bot_con, remote_space.as_str())
            .await
            .expect("sync_space_members_v2");
    assert!(synced);
    let meta = store
        .read(|r| space_v2::get_meta(r, &space_id))
        .unwrap()
        .unwrap();
    assert!(meta.members_complete);
    assert_eq!(meta.human_member_count, Some(2));
    assert_eq!(meta.external_boundary, ExternalBoundary::InternalOnly);
    let row = store
        .read(|r| channel_spaces::rows::get(r, &space_id))
        .unwrap()
        .unwrap();
    assert_eq!(
        row.membership_verified_conn.as_deref(),
        Some(h.bot_con.as_str())
    );

    // 2. store-web S2: `space_v2::update_meta(..., verified_conn: None)` MUST clear
    //    `membership_verified_conn` and `membership_verified_at` to NULL!
    store
        .write(|w| {
            space_v2::update_meta(
                w,
                WS,
                &space_id,
                &space_v2::SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    member_count: Some(3),
                    human_member_count: Some(2),
                    bot_member_count: Some(1),
                    external_boundary: ExternalBoundary::Unknown,
                    members_complete: false,
                    verified_conn: None,
                },
                steve_types::SpaceEventKind::Data,
                now + 10,
            )
        })
        .unwrap();
    let cleared = store
        .read(|r| channel_spaces::rows::get(r, &space_id))
        .unwrap()
        .unwrap();
    assert_eq!(
        cleared.membership_verified_conn, None,
        "update_meta with verified_conn=None must clear membership_verified_conn"
    );
    assert_eq!(cleared.membership_verified_at, None);

    // 3. `SpaceUpdated(Renamed)` MUST NOT resurrect `membership_verified_conn` or `members_complete`!
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_b4_rename",
            now + 20,
            InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: remote_space.clone(),
                change: SpaceChangeKind::Renamed,
                metadata: Some(SpaceMetadata {
                    space_id: remote_space.clone(),
                    kind: V2SpaceKind::Group,
                    name: "Renamed Eng".into(),
                    topic: None,
                    avatar_url: None,
                    avatar_asset_id: None,
                    member_count: Some(3),
                    human_member_count: Some(2),
                    bot_member_count: Some(1),
                    external_boundary: ExternalBoundary::InternalOnly,
                    shared_space_key: None,
                    archived: false,
                    native_url: None,
                }),
            }),
        ),
    )
    .await
    .expect("renamed");
    let after_rename = store
        .read(|r| channel_spaces::rows::get(r, &space_id))
        .unwrap()
        .unwrap();
    assert_eq!(
        after_rename.membership_verified_conn, None,
        "SpaceUpdated(Renamed) must never resurrect membership verification"
    );
    assert_eq!(after_rename.name, "Renamed Eng");

    // 4. Re-sync completely, then apply `MembershipChanged`: MUST invalidate `members_complete`,
    //    `human_member_count`, and `membership_verified_conn`!
    assert!(
        h.ch.sync_space_members_v2(WS, &h.bot_con, remote_space.as_str())
            .await
            .unwrap()
    );
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_b4_mem_add",
            now + 30,
            InboundEvent::MembershipChanged(MembershipEvent {
                space_id: remote_space.clone(),
                change: MembershipChangeKind::Added,
                members: vec![SpaceMember {
                    principal: PrincipalRef::human("u_new", "Newcomer"),
                    role: MemberRole::Member,
                    joined_at: Some(TimestampMs::new(now + 30)),
                }],
                external_boundary: None,
                member_count: Some(4),
            }),
        ),
    )
    .await
    .expect("membership changed");
    let after_mem_meta = store
        .read(|r| space_v2::get_meta(r, &space_id))
        .unwrap()
        .unwrap();
    assert!(!after_mem_meta.members_complete);
    assert_eq!(after_mem_meta.human_member_count, None);
    let after_mem_row = store
        .read(|r| channel_spaces::rows::get(r, &space_id))
        .unwrap()
        .unwrap();
    assert_eq!(after_mem_row.membership_verified_conn, None);

    // 5. Truncated/incomplete member page fails closed (`members_complete = false`, `verified = None`).
    driver.upsert_space(
        SpaceMetadata {
            space_id: remote_space.clone(),
            kind: V2SpaceKind::Group,
            name: "Renamed Eng".into(),
            topic: None,
            avatar_url: None,
            avatar_asset_id: None,
            member_count: Some(10),
            human_member_count: None,
            bot_member_count: None,
            external_boundary: ExternalBoundary::InternalOnly,
            shared_space_key: None,
            archived: false,
            native_url: None,
        },
        vec![SpaceMember {
            principal: PrincipalRef::human("u_owner_b4", "Owner"),
            role: MemberRole::Owner,
            joined_at: None,
        }],
        false, // incomplete!
    );
    let incomplete_sync =
        h.ch.sync_space_members_v2(WS, &h.bot_con, remote_space.as_str())
            .await
            .unwrap();
    assert!(!incomplete_sync, "incomplete member list must fail closed");
    let inc_meta = store
        .read(|r| space_v2::get_meta(r, &space_id))
        .unwrap()
        .unwrap();
    assert!(!inc_meta.members_complete);

    // 6. Disconnected v2 space (`connection_id == ""`) STILL runs v2 completeness fail-closed check
    //    in `evaluate_space_audience` (never silently falls back to legacy `member_count`).
    let mut disconnected_row = store
        .read(|r| channel_spaces::rows::get(r, &space_id))
        .unwrap()
        .unwrap();
    disconnected_row.connection_id = String::new();
    let eval = store
        .read(|r| evaluate_space_audience(r, &disconnected_row, "acc_missing", ME, now + 40))
        .unwrap();
    assert_eq!(
        eval.scope,
        AudienceScope::SpaceOnly,
        "disconnected unverified v2 space must fail closed to SpaceOnly"
    );

    // 7. `ExternalBoundary::Unknown` on a v2 space disables `research` & `items` in `converse`!
    store
        .write(|w| {
            space_v2::update_meta(
                w,
                WS,
                &space_id,
                &space_v2::SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    member_count: Some(3),
                    human_member_count: Some(2),
                    bot_member_count: Some(1),
                    external_boundary: ExternalBoundary::Unknown,
                    members_complete: true,
                    verified_conn: None,
                },
                steve_types::SpaceEventKind::Data,
                now + 50,
            )
        })
        .unwrap();
    // Configure space rules to Reply so an inbound message reaches `converse`.
    let rules_json = serde_json::json!([{"when": {"kind": "all"}, "act": "reply"}]);
    let empty_defaults = serde_json::json!({});
    store
        .write(|w| {
            space_prefs::configure(
                w,
                &space_id,
                &space_prefs::Settings {
                    duty: "",
                    rules: Some(&rules_json),
                    participation_mode: steve_types::ParticipationMode::Active,
                    item_intake: None,
                    item_intake_set_by: None,
                    collab: false,
                    memory_scope: "space",
                    disclosure: "internal",
                    item_defaults: &empty_defaults,
                    revision: 1,
                },
                now + 50,
            )
        })
        .unwrap();
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_b4_unknown_msg",
            now + 60,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    remote_space.clone(),
                    PlatformMessageId::new("om_b4_unk"),
                ),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("u_peer_b4", "Peer"),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("check unknown boundary"),
                created_at: TimestampMs::new(now + 60),
                edited_at: None,
                mentions_self: true,
                is_backfill: false,
                reactions: vec![],
                deleted: None,
            }),
        ),
    )
    .await
    .expect("inbound msg");
    let turns = h.thread.turns();
    assert_eq!(turns.len(), 1);
    assert!(
        !turns[0].research && !turns[0].items,
        "v2 space with ExternalBoundary::Unknown must disable research and items fail-closed"
    );
}

/// B5: Unified outbound write gates enforce `WritePolicy`, `AuthState`, `AuthStateChanged` config
/// sync, Hub `msg.send` / `msg.send_as_user` caps, `write_blocks`, `Attention::Blocked`,
/// `ReplyAsYou::Off`, and `close_bot_turn` refuses without leaking body text.
#[tokio::test]
async fn b5_unified_write_gates_block_forbidden_policy_auth_caps_blocks_and_space_policy() {
    let h = setup_harness();
    let store = h.env.store();
    let now = h.ch.now();

    let (bot_space, bot_msg) =
        seed_private_dm_space_and_msg(store, &h.bot_con, DEFAULT_DIRECT_SPACE, "om_b5_bot", now);
    let (own_space, own_msg) = seed_space_and_msg(store, &h.own_con, "oc_b5_own", "om_b5_own", now);

    let bot_fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let bot_hello = bot_fake.hello().await.unwrap();
    let bot_bound =
        h.ch.drivers()
            .register(&h.bot_con, bot_fake.clone(), bot_hello);

    let own_fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let own_hello = own_fake.hello().await.unwrap();
    let own_bound =
        h.ch.drivers()
            .register(&h.own_con, own_fake.clone(), own_hello);

    // 1. AuthStateChanged with WritePolicy::Forbidden updates BOTH BoundDriver AND connections.config
    //    and blocks `send_intent` + `open_bot_turn`!
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bot_bound,
        env_of(
            "ev_b5_auth_forbid",
            now + 1,
            InboundEvent::AuthStateChanged(AuthStateEvent {
                auth_state: AuthState::Ready,
                write_policy: WritePolicy::Forbidden,
                reason_code: Some("read_only_token".into()),
            }),
        ),
    )
    .await
    .expect("auth state changed");
    assert_eq!(
        bot_bound.effective_hello().write_policy,
        WritePolicy::Forbidden
    );
    let conn_row = store
        .read(|r| steve_store::Connections(r).get(&h.bot_con))
        .unwrap()
        .unwrap();
    assert_eq!(
        conn_row.config.get("write_policy").and_then(|v| v.as_str()),
        Some("forbidden")
    );
    let send_err = send_intent(
        &bot_bound,
        Some(store),
        None,
        &OutboundIntent {
            idempotency_key: "b5-forbid-1".into(),
            space_id: RemoteSpaceId::new(DEFAULT_DIRECT_SPACE),
            space_kind: V2SpaceKind::Direct,
            thread: ThreadTarget::MainTimeline,
            reply_to: None,
            broadcast_to_space: false,
            requester: None,
            body: OutboundBody::Blocks(parse_markdown_blocks("blocked text")),
            attribution: OutboundAttribution::default(),
            silent: false,
            suppress_link_previews: false,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(send_err.code, ChannelErrorCode::WriteForbidden);

    // Restore WritePolicy::Allowed via AuthStateChanged.
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bot_bound,
        env_of(
            "ev_b5_auth_allow",
            now + 2,
            InboundEvent::AuthStateChanged(AuthStateEvent {
                auth_state: AuthState::Ready,
                write_policy: WritePolicy::Allowed,
                reason_code: None,
            }),
        ),
    )
    .await
    .expect("auth restored");

    // 2. Open a Bot live turn, then disable Hub `msg.send` cap -> `close_bot_turn` MUST refuse
    //    with WriteForbidden AND close the card as `Blocked` WITHOUT leaking final_markdown!
    let turn_id = TurnId::new("b5_turn_cap_revoked");
    h.ch.live_turns()
        .open_bot_turn(
            &bot_bound,
            Some(store),
            OpenBotTurnParams {
                turn_id: turn_id.clone(),
                idempotency_key: IdempotencyKey::new("b5-open-cap"),
                workspace_id: WS.into(),
                connection_id: h.bot_con.clone(),
                hub_space_id: bot_space.clone(),
                remote_space_id: RemoteSpaceId::new(DEFAULT_DIRECT_SPACE),
                space_kind: V2SpaceKind::Direct,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: Some(bot_msg.clone()),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                owner_principal_ids: vec![],
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: None,
            },
            now + 3,
        )
        .await
        .expect("open turn before cap revoke");

    // Disable `msg.send` cap on Bot connection.
    store
        .write(|w| {
            let mut row = steve_store::Connections(w).get(&h.bot_con)?.unwrap();
            row.caps.retain(|c| c != "msg.send");
            steve_store::Connections(w).update(&row, now + 4)
        })
        .expect("disable msg.send");
    let close_err =
        h.ch.live_turns()
            .close_bot_turn(
                &bot_bound,
                Some(store),
                &turn_id,
                CloseBotTurnParams {
                    idempotency_key: IdempotencyKey::new("b5-close-cap"),
                    status: TurnTerminalStatus::Completed,
                    final_markdown: Some("TOP SECRET BODY THAT MUST NOT LEAK".into()),
                    error: None,
                    usage: None,
                    footer: None,
                },
                now + 5,
            )
            .await
            .unwrap_err();
    assert_eq!(close_err.code, ChannelErrorCode::WriteForbidden);
    let closed_turn = bot_fake.live_turn(&turn_id).unwrap();
    assert_eq!(
        closed_turn.terminal_status,
        Some(TurnTerminalStatus::Blocked)
    );
    assert!(
        closed_turn
            .final_markdown
            .as_deref()
            .is_none_or(|m| !m.contains("TOP SECRET")),
        "refused close must never leak final_markdown"
    );

    // 3. DelegatedUser proxy gates: `ParticipationMode::Off`, `Attention::Blocked`, and disabled
    //    `msg.send_as_user` MUST block `enforce_write_gate(DelegatedUserProxy)` & `thread_append`!
    let gate_cx = WriteGateCx {
        ws: WS,
        connection_id: &h.own_con,
        hub_space_id: &own_space,
        now_ms: now + 10,
        requirement: WriteGateRequirement::DelegatedUserProxy,
        text: Some("hello"),
    };
    // Initially allowed (FakeChannel::seed_connection enables msg.send_as_user).
    assert!(enforce_write_gate(WriteGatePath::ThreadAppend, store, &own_bound, &gate_cx).is_ok());

    // ParticipationMode::Off blocks proxy writes!
    store
        .write(|w| {
            space_prefs::set_participation_mode(
                w,
                &own_space,
                steve_types::ParticipationMode::Off,
                true,
                1,
                now + 11,
            )
        })
        .unwrap();
    assert_eq!(
        enforce_write_gate(WriteGatePath::ThreadAppend, store, &own_bound, &gate_cx)
            .unwrap_err()
            .code,
        ChannelErrorCode::WriteForbidden
    );
    store
        .write(|w| {
            space_prefs::set_participation_mode(
                w,
                &own_space,
                steve_types::ParticipationMode::Active,
                true,
                2,
                now + 12,
            )
        })
        .unwrap();

    // Attention::Blocked blocks writes!
    store
        .write(|w| {
            space_prefs::set(
                w,
                WS,
                &own_space,
                Preference::Attention("blocked"),
                now + 13,
            )
        })
        .unwrap();
    assert_eq!(
        enforce_write_gate(WriteGatePath::ThreadAppend, store, &own_bound, &gate_cx)
            .unwrap_err()
            .code,
        ChannelErrorCode::WriteForbidden
    );
    store
        .write(|w| space_prefs::set(w, WS, &own_space, Preference::Attention("normal"), now + 14))
        .unwrap();

    // Disabling `msg.send_as_user` blocks proxy writes!
    store
        .write(|w| {
            let mut row = steve_store::Connections(w).get(&h.own_con)?.unwrap();
            row.caps.retain(|c| c != "msg.send_as_user");
            steve_store::Connections(w).update(&row, now + 15)
        })
        .unwrap();
    let ta = ThreadAppendCoordinator::new();
    let ta_err = ta
        .start_bound_task(
            store,
            &own_bound,
            ThreadAppendStartParams {
                workspace_id: WS.into(),
                task_id: "item_b5_blocked".into(),
                connection_id: h.own_con.clone(),
                hub_space_id: own_space,
                remote_space_id: RemoteSpaceId::new("oc_b5_own"),
                space_kind: V2SpaceKind::Group,
                existing_thread_id: Some(ThreadId::new("th_b5")),
                trigger_locator: None,
                trigger_message_id: Some(own_msg),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                trigger_text: "run check".into(),
                locale: None,
                show_ai_mark: Some(true),
                idempotency_key: None,
            },
            ThreadAppendPolicy::default(),
            now + 16,
        )
        .await
        .unwrap_err();
    assert!(
        ta_err.to_string().contains("write_forbidden")
            || ta_err.to_string().contains("WriteForbidden"),
        "expected WriteForbidden error, got: {ta_err}"
    );
    assert!(own_fake.sent_messages().is_empty());
}

/// S7: Approval TTL expiry + sweep, HumanInput timeout settlement, repeated unnamed `SteveTool`
/// distinct activities, `SteveDraft` rewrite -> `AnswerCommitted`, `collect_attachments`
/// (Audio/Video/Sticker + safe `CardAction::Link`), pre-deleted `MessageCreated`, and
/// `thread_append` missing-anchor / stage-scoped dedup / chunk-2 `Existing` thread invariants.
#[tokio::test]
async fn s7_lifecycle_edge_cases_ttls_unnamed_tools_attachments_and_thread_append() {
    let h = setup_harness();
    let store = h.env.store();
    let now = h.ch.now();

    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let hello = fake.hello().await.unwrap();
    let registry = DriverRegistry::new();
    let bound = registry.register(&h.bot_con, fake.clone(), hello);
    let bridge = LiveTurnBridge::new();

    // 1. PendingApproval TTL expiry on late callback + `sweep_expired_prompts`.
    let apr1 = PromptRequestId::new("s7_apr_1");
    let apr1_rcpt = bridge
        .send_approval_prompt(
            &bound,
            None,
            SendApprovalParams {
                request_id: apr1.clone(),
                idempotency_key: IdempotencyKey::new("s7-apr-1"),
                decision_id: None,
                turn_id: None,
                workspace_id: WS.into(),
                connection_id: h.bot_con.clone(),
                hub_space_id: "spc_s7".into(),
                target: OutboundTarget::main_timeline(DEFAULT_GROUP_SPACE),
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                tool_name: "deploy".into(),
                reason: "Deploy".into(),
                rule_note: None,
                locale: None,
            },
            now,
        )
        .await
        .unwrap();
    let (act_id, vals) = InteractionAction::ApprovalDecide {
        request_id: apr1.clone(),
        decision: ApprovalDecisionKind::AllowOnce,
    }
    .to_action_and_values();
    let late = bridge
        .handle_interaction_event(
            &bound,
            None,
            &InteractionEvent {
                interaction_id: InteractionId::new("s7_late_apr"),
                deadline_ms: 2_500,
                space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                thread_id: None,
                target: apr1_rcpt.locator,
                actor: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                action_id: act_id,
                values: vals,
            },
            now + APPROVAL_PROMPT_TTL_MS + 1,
        )
        .await
        .unwrap();
    assert_eq!(
        late,
        HandledInteraction::Rejected {
            reason: "expired",
            code: NoticeCode::ActionExpired,
        }
    );
    assert_eq!(
        fake.approval_prompt(&apr1).unwrap().outcome,
        Some(ApprovalOutcome::Cancelled),
        "expired approval callback must settle IM card in place"
    );

    // 2. PendingHumanInput sweep settles `TimedOut`.
    let ask1 = PromptRequestId::new("s7_ask_1");
    bridge
        .send_human_input_prompt(
            &bound,
            None,
            SendHumanInputParams {
                request_id: ask1.clone(),
                idempotency_key: IdempotencyKey::new("s7-ask-1"),
                decision_id: None,
                turn_id: None,
                workspace_id: WS.into(),
                connection_id: h.bot_con.clone(),
                hub_space_id: "spc_s7".into(),
                target: OutboundTarget::main_timeline(DEFAULT_GROUP_SPACE),
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                owner_principal_ids: vec![],
                title: None,
                questions: vec![HumanInputQuestion {
                    id: "q1".into(),
                    prompt: "Target?".into(),
                    options: vec![
                        HumanInputOption {
                            value: "a".into(),
                            label: "A".into(),
                            description: None,
                        },
                        HumanInputOption {
                            value: "b".into(),
                            label: "B".into(),
                            description: None,
                        },
                    ],
                    multi_select: false,
                    allow_free_text: true,
                    required: true,
                }],
                timeout_secs: 60,
                locale: None,
            },
            now,
        )
        .await
        .unwrap();
    let swept = bridge.sweep_expired_prompts(&registry, now + 61_000).await;
    assert_eq!(swept, 1);
    assert_eq!(
        fake.human_input_prompt(&ask1).unwrap().outcome,
        Some(HumanInputOutcome::TimedOut)
    );

    // 3. Repeated unnamed `SteveTool` (`call: None`, same name) emits distinct `ActivityStarted`,
    //    and `SteveDraft` rewrite emits `AnswerCommitted` (no duplicated delta).
    let turn_id = TurnId::new("s7_turn_events");
    bridge
        .open_bot_turn(
            &bound,
            None,
            OpenBotTurnParams {
                turn_id: turn_id.clone(),
                idempotency_key: IdempotencyKey::new("s7-open-ev"),
                workspace_id: WS.into(),
                connection_id: h.bot_con.clone(),
                hub_space_id: "spc_s7".into(),
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: V2SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: None,
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                owner_principal_ids: vec![],
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: None,
            },
            now,
        )
        .await
        .unwrap();
    let ws_id = WorkspaceId::from(WS);
    let mid = MessageId::from("m_s7");
    for running in [true, false, true, false] {
        bridge
            .forward_work_live_event(
                &bound,
                &turn_id,
                &WorkLiveEvent::SteveTool {
                    ws: ws_id.clone(),
                    space: Some("chan:spc_s7".into()),
                    mid: mid.clone(),
                    run: "r1".into(),
                    name: "read_file".into(),
                    brief: "read".into(),
                    ok: true,
                    kind: "read".into(),
                    running,
                    call: None,
                    started_at: None,
                    at: None,
                    description: String::new(),
                    step_started_at: None,
                    ms: Some(12),
                    excerpt: None,
                    error: None,
                },
            )
            .await
            .unwrap();
    }
    bridge
        .forward_work_live_event(
            &bound,
            &turn_id,
            &WorkLiveEvent::SteveDraft {
                ws: ws_id.clone(),
                space: Some("chan:spc_s7".into()),
                mid: mid.clone(),
                thought: String::new(),
                text: "Initial draft text".into(),
            },
        )
        .await
        .unwrap();
    bridge
        .forward_work_live_event(
            &bound,
            &turn_id,
            &WorkLiveEvent::SteveDraft {
                ws: ws_id,
                space: Some("chan:spc_s7".into()),
                mid,
                thought: String::new(),
                text: "Completely rewritten answer".into(),
            },
        )
        .await
        .unwrap();

    let evs = fake.live_turn(&turn_id).unwrap().events;
    let started_ids: Vec<&str> = evs
        .iter()
        .filter_map(|(_, e)| match e {
            TurnEvent::ActivityStarted { activity_id, .. } => Some(activity_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        started_ids.len(),
        2,
        "two unnamed calls must emit two ActivityStarted"
    );
    assert_ne!(
        started_ids[0], started_ids[1],
        "distinct activity_ids required"
    );
    assert!(
        evs.iter().any(|(_, e)| matches!(
            e,
            TurnEvent::AnswerCommitted { markdown } if markdown == "Completely rewritten answer"
        )),
        "rewritten draft must emit AnswerCommitted instead of duplicated AnswerDelta"
    );

    // 4. `inbound_v2`: `Audio`/`Video`/`Sticker` + safe `CardAction::Link` collected cleanly
    //    (javascript: link dropped); pre-deleted `MessageCreated` records deleted & skips responder.
    let v2_bound =
        v2_session::register_v2_driver(&h.ch, WS, &h.bot_con, fake.clone(), Duration::from_secs(5))
            .await
            .unwrap();
    let rich = MessageContent {
        blocks: vec![
            ContentBlock::Attachment {
                attachment: AttachmentRef {
                    kind: MediaKind::Audio,
                    asset_id: AssetId::from("a.audio.1"),
                    downloadable: true,
                    name: Some("voice.ogg".into()),
                    mime: Some("audio/ogg".into()),
                    size_bytes: Some(1234),
                    width: None,
                    height: None,
                    duration_ms: Some(4000),
                    is_voice_note: true,
                    transcript: None,
                    caption: None,
                },
            },
            ContentBlock::Card {
                card: SemanticCard {
                    header: Some(CardHeader {
                        title: "Alert".into(),
                        subtitle: None,
                        tone: CardTone::Info,
                    }),
                    body: vec![],
                    fields: vec![],
                    actions: vec![
                        CardAction::Link {
                            label: "View".into(),
                            url: "https://example.invalid/ok".into(),
                        },
                        CardAction::Link {
                            label: "Evil".into(),
                            url: "javascript:alert(1)".into(),
                        },
                    ],
                    footer: None,
                },
            },
        ],
        plain_fallback: "voice + card".into(),
        provenance: Default::default(),
    };
    let stored = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &v2_bound,
        env_of(
            "ev_s7_att",
            now + 100,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                    PlatformMessageId::new("om_s7_att"),
                ),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                actor_origin: ActorOrigin::Peer,
                content: rich,
                created_at: TimestampMs::new(now + 100),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: vec![],
                deleted: None,
            }),
        ),
    )
    .await
    .unwrap();
    let InboundV2Outcome::StoredMessage {
        message_id: att_mid,
        ..
    } = stored
    else {
        panic!("expected StoredMessage");
    };
    let att_msg = steve_channels::messages::get(store, &att_mid)
        .unwrap()
        .unwrap();
    let atts = att_msg.attachments.as_array().expect("attachments array");
    assert!(
        atts.iter().any(|a| {
            a["type"] == "file"
                && a["kind"] == "audio"
                && a["name"] == "voice.ogg"
                && a.get("key").is_none()
        }),
        "Audio attachment must be projected as file/audio without raw provider key: {atts:?}"
    );
    assert!(
        atts.iter().any(|a| {
            a["type"] == "card"
                && a["blocks"].as_array().is_some_and(|blocks| {
                    blocks.iter().any(|b| {
                        b["t"] == "buttons"
                            && b["items"].as_array().is_some_and(|items| {
                                items
                                    .iter()
                                    .any(|item| item["url"] == "https://example.invalid/ok")
                            })
                    })
                })
        }),
        "safe https CardAction::Link must be collected in card buttons: {atts:?}"
    );
    assert!(
        !serde_json::to_string(atts).unwrap().contains("javascript:"),
        "unsafe javascript: CardAction::Link must be dropped: {atts:?}"
    );

    // Pre-deleted MessageCreated must be recorded as deleted and skip responder!
    let turns_before = h.thread.turns().len();
    let del_stored = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &v2_bound,
        env_of(
            "ev_s7_predel",
            now + 101,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                    PlatformMessageId::new("om_s7_predel"),
                ),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("already recalled"),
                created_at: TimestampMs::new(now + 101),
                edited_at: None,
                mentions_self: true,
                is_backfill: true,
                reactions: vec![],
                deleted: Some(MessageDeletedInfo {
                    deleted_at: TimestampMs::new(now + 102),
                    reason: DeleteReason::RecalledBySender,
                }),
            }),
        ),
    )
    .await
    .unwrap();
    let InboundV2Outcome::StoredMessage {
        message_id: del_mid,
        ..
    } = del_stored
    else {
        panic!("expected StoredMessage");
    };
    let del_row = steve_channels::messages::get(store, &del_mid)
        .unwrap()
        .unwrap();
    assert_eq!(del_row.status, "recalled");
    assert_eq!(
        h.thread.turns().len(),
        turns_before,
        "pre-deleted msg must skip responder"
    );

    // 5. `thread_append`: missing anchor fails closed; intervening Blocked does not reset
    //    Milestone dedup; chunk 2+ never repeats `ThreadTarget::StartFromMessage`!
    let own_fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let own_hello = own_fake.hello().await.unwrap();
    let own_bound = registry.register(&h.own_con, own_fake.clone(), own_hello);
    let trig_loc = own_fake.inject_message(
        DEFAULT_GROUP_SPACE,
        PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
        ActorOrigin::Peer,
        MessageContent::plain("start thread from msg"),
        None,
        None,
    );
    let trig_ext = trig_loc
        .platform_id
        .as_ref()
        .expect("platform_id")
        .as_str()
        .to_owned();
    let (own_space, own_mid) =
        seed_space_and_msg(store, &h.own_con, DEFAULT_GROUP_SPACE, &trig_ext, now);
    let ta = ThreadAppendCoordinator::new();

    // Missing both existing_thread_id and trigger_locator -> fail closed!
    let missing_anchor = ta
        .start_bound_task(
            store,
            &own_bound,
            ThreadAppendStartParams {
                workspace_id: WS.into(),
                task_id: "item_s7_no_anchor".into(),
                connection_id: h.own_con.clone(),
                hub_space_id: own_space.clone(),
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: V2SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: Some(own_mid.clone()),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                trigger_text: "no anchor".into(),
                locale: None,
                show_ai_mark: Some(true),
                idempotency_key: None,
            },
            ThreadAppendPolicy::default(),
            now + 200,
        )
        .await;
    assert_eq!(
        missing_anchor.unwrap(),
        ThreadAppendOutcome::StoppedRootWithdrawn {
            error_code: ChannelErrorCode::ThreadNotFound,
        },
        "missing thread/root anchor must fail closed"
    );
    assert!(
        own_fake.sent_messages().is_empty(),
        "missing anchor must never fall back to MainTimeline"
    );

    // Start valid task via trigger_locator (StartFromMessage), test Blocked does not reset
    // Milestone dedup, AND test multi-chunk terminal does not repeat StartFromMessage on chunk 2!
    let started = ta
        .start_bound_task(
            store,
            &own_bound,
            ThreadAppendStartParams {
                workspace_id: WS.into(),
                task_id: "item_s7_dedup".into(),
                connection_id: h.own_con.clone(),
                hub_space_id: own_space,
                remote_space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                space_kind: V2SpaceKind::Group,
                existing_thread_id: None,
                trigger_locator: Some(trig_loc),
                trigger_message_id: Some(own_mid),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                trigger_text: "start thread from msg".into(),
                locale: None,
                show_ai_mark: Some(true),
                idempotency_key: None,
            },
            ThreadAppendPolicy::default(),
            now + 210,
        )
        .await
        .unwrap();
    assert!(
        matches!(started, ThreadAppendOutcome::Sent { .. }),
        "{started:?}"
    );

    // Send milestone M1, then Blocked B1, then same milestone M1 after cooldown -> MUST dedup!
    assert!(matches!(
        ta.append_node(
            store,
            &own_bound,
            WS,
            "item_s7_dedup",
            ThreadAppendNode::Milestone {
                text: "Milestone alpha".into(),
                idempotency_key: Some("s7-ms-a".into()),
            },
            None,
            ThreadAppendPolicy::default(),
            now + 240_000,
        )
        .await
        .unwrap(),
        ThreadAppendOutcome::Sent { .. }
    ));
    assert!(matches!(
        ta.append_node(
            store,
            &own_bound,
            WS,
            "item_s7_dedup",
            ThreadAppendNode::Blocked {
                error: "Transient error".into(),
                diag_seq: Some(1),
                idempotency_key: Some("s7-blk-1".into()),
            },
            None,
            ThreadAppendPolicy::default(),
            now + 245_000,
        )
        .await
        .unwrap(),
        ThreadAppendOutcome::Sent { .. }
    ));
    assert_eq!(
        ta.append_node(
            store,
            &own_bound,
            WS,
            "item_s7_dedup",
            ThreadAppendNode::Milestone {
                text: "Milestone alpha".into(),
                idempotency_key: Some("s7-ms-a-dup".into()),
            },
            None,
            ThreadAppendPolicy::default(),
            now + 280_000,
        )
        .await
        .unwrap(),
        ThreadAppendOutcome::SkippedDuplicate,
        "intervening Blocked must never reset Milestone dedup history"
    );

    // Multi-chunk terminal with small max_chunk_chars: verify chunk 2 uses ThreadTarget::Existing,
    // never repeating StartFromMessage!
    let before = own_fake.sent_messages().len();
    let long_body = "Paragraph one with lots of detail for chunking test.\n\n".repeat(10);
    let term_res = ta
        .append_node(
            store,
            &own_bound,
            WS,
            "item_s7_dedup",
            ThreadAppendNode::Terminal {
                stage: TaskStage::Completed,
                body: long_body,
                mention_requester: true,
                diag_seq: None,
                idempotency_key: Some("s7-term-chunks".into()),
            },
            None,
            ThreadAppendPolicy {
                max_chunk_chars: 140,
                ..ThreadAppendPolicy::default()
            },
            now + 300_000,
        )
        .await
        .unwrap();
    assert!(matches!(
        term_res,
        ThreadAppendOutcome::Sent { chunks_sent, .. } if chunks_sent >= 2
    ));
    let sent_chunks = &own_fake.sent_messages()[before..];
    assert!(sent_chunks.len() >= 2);
    for (idx, (req, _)) in sent_chunks.iter().enumerate() {
        assert!(
            !matches!(req.target.thread, ThreadTarget::StartFromMessage { .. }),
            "chunk {idx} on an established thread must use Existing, never StartFromMessage: {:?}",
            req.target.thread
        );
    }

    // Verify `ChannelError::simple` used to ensure import cleanliness.
    let _ = ChannelError::simple(
        ChannelErrorCode::MessageNotFound,
        RetryDirective::Never,
        ErrorScope::Operation,
    );
}

struct PaginatedMembersDriver {
    inner: Arc<FakeChannelDriver>,
    responses: Mutex<std::collections::VecDeque<Result<MemberListPage, ChannelError>>>,
}

impl PaginatedMembersDriver {
    fn new(
        inner: Arc<FakeChannelDriver>,
        pages: Vec<Result<MemberListPage, ChannelError>>,
    ) -> Self {
        Self {
            inner,
            responses: Mutex::new(pages.into()),
        }
    }
}

#[async_trait]
impl ChannelDriver for PaginatedMembersDriver {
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
    ) -> Result<steve_channel_api::ChannelCapabilities, ChannelError> {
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
        self.inner.get_space(space_id).await
    }
    async fn list_spaces(&self, req: SpaceListReq) -> Result<SpaceListPage, ChannelError> {
        self.inner.list_spaces(req).await
    }
    async fn list_members(&self, _req: MemberListReq) -> Result<MemberListPage, ChannelError> {
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                Ok(MemberListPage {
                    members: Vec::new(),
                    next_page_token: None,
                    complete: false,
                })
            })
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

/// R2-B2 regression: Bot live streaming turns (`open_bot_turn` & `push_turn_event_with_store`)
/// MUST refuse external, unverified `SpaceOnly`, and multi-human `Workspace` spaces fail-closed,
/// allow strictly verified `Private` owner-only spaces, and immediately halt mid-turn streaming on
/// auth revocation, `write_blocks`, or audience downgrade.
#[tokio::test]
async fn r2_b2_bot_live_streaming_requires_strict_private_audience_and_halts_on_midturn_revocation()
{
    let h = setup_harness();
    let store = h.env.store();
    let now = h.ch.now();

    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let bound =
        v2_session::register_v2_driver(&h.ch, WS, &h.bot_con, fake.clone(), Duration::from_secs(5))
            .await
            .expect("register driver");

    // 1. External group (`HasExternal` / `SpaceOnly`) -> refused.
    let (ext_space, _) = seed_space_and_msg(store, &h.bot_con, "oc_b2_ext", "om_b2_ext", now);
    store
        .write(|w| {
            space_v2::update_meta(
                w,
                WS,
                &ext_space,
                &space_v2::SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    external_boundary: ExternalBoundary::HasExternal,
                    members_complete: true,
                    member_count: Some(2),
                    human_member_count: Some(1),
                    bot_member_count: Some(1),
                    verified_conn: None,
                },
                steve_types::SpaceEventKind::Data,
                now,
            )
        })
        .unwrap();

    // 2. Unverified internal group (`SpaceOnly`) -> refused.
    let (unverified_space, _) =
        seed_space_and_msg(store, &h.bot_con, "oc_b2_unv", "om_b2_unv", now);

    // 3. Verified multi-human workspace group (`AudienceScope::Workspace`) -> refused.
    let (ws_space, _) = seed_space_and_msg(store, &h.bot_con, "oc_b2_ws", "om_b2_ws", now);
    store
        .write(|w| {
            let me_party = steve_store::Contacts::new(w).me(WS, ME)?.expect("me");
            let mut other_new = steve_store::NewParty::new("contact", "Other Member", ME);
            other_new.user_id = Some(OTHER.into());
            let other_party = steve_store::Contacts::new(w).insert(WS, &other_new)?;
            let me_acc = ensure_fake_account(w, &me_party.id, DEFAULT_OWNER_ID, "Owner")?;
            let other_acc = ensure_fake_account(w, &other_party.id, "u_other_b2", "Other")?;
            channel_spaces::members::add(w, WS, &ws_space, &me_acc, "member", now)?;
            channel_spaces::members::add(w, WS, &ws_space, &other_acc, "member", now)?;
            space_v2::update_meta(
                w,
                WS,
                &ws_space,
                &space_v2::SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    external_boundary: ExternalBoundary::InternalOnly,
                    members_complete: true,
                    member_count: Some(3),
                    human_member_count: Some(2),
                    bot_member_count: Some(1),
                    verified_conn: Some(&h.bot_con),
                },
                steve_types::SpaceEventKind::Data,
                now,
            )
        })
        .unwrap();
    let ws_eval = store
        .read(|r| {
            let row = channel_spaces::rows::get(r, &ws_space)?.unwrap();
            let (acc, _) = steve_channels::bindings::connection_account(r, WS, &h.bot_con).unwrap();
            evaluate_space_audience(r, &row, &acc, ME, now)
        })
        .unwrap();
    assert_eq!(ws_eval.scope, AudienceScope::Workspace);

    for (idx, (hub_sp, remote_sp)) in [
        (&ext_space, "oc_b2_ext"),
        (&unverified_space, "oc_b2_unv"),
        (&ws_space, "oc_b2_ws"),
    ]
    .iter()
    .enumerate()
    {
        let err =
            h.ch.live_turns()
                .open_bot_turn(
                    &bound,
                    Some(store),
                    OpenBotTurnParams {
                        turn_id: TurnId::new(format!("r2_b2_refused_{idx}")),
                        idempotency_key: IdempotencyKey::new(format!("r2-b2-refused-{idx}")),
                        workspace_id: WS.into(),
                        connection_id: h.bot_con.clone(),
                        hub_space_id: (*hub_sp).clone(),
                        remote_space_id: RemoteSpaceId::new(*remote_sp),
                        space_kind: V2SpaceKind::Group,
                        existing_thread_id: None,
                        trigger_locator: None,
                        trigger_message_id: None,
                        sender_account_id: None,
                        requester: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                        owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                        task_id: None,
                        placement: BotPlacementPolicy::default(),
                        can_stop: true,
                        locale: None,
                    },
                    now + idx as i64,
                )
                .await
                .expect_err("non-Private spaces must refuse Bot live streaming");
        assert_eq!(err.code, ChannelErrorCode::WriteForbidden);
    }
    assert!(fake.live_turns().is_empty());

    // 4. Verified Private owner-only DM space opens cleanly and streams events until revoked.
    let (priv_space, priv_msg) =
        seed_private_dm_space_and_msg(store, &h.bot_con, DEFAULT_DIRECT_SPACE, "om_b2_priv", now);
    let turn_id = TurnId::new("r2_b2_priv_turn");
    h.ch.live_turns()
        .open_bot_turn(
            &bound,
            Some(store),
            OpenBotTurnParams {
                turn_id: turn_id.clone(),
                idempotency_key: IdempotencyKey::new("r2-b2-priv"),
                workspace_id: WS.into(),
                connection_id: h.bot_con.clone(),
                hub_space_id: priv_space.clone(),
                remote_space_id: RemoteSpaceId::new(DEFAULT_DIRECT_SPACE),
                space_kind: V2SpaceKind::Direct,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: Some(priv_msg),
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: None,
            },
            now + 10,
        )
        .await
        .expect("private DM opens live turn");
    h.ch.live_turns()
        .push_turn_event_with_store(
            &bound,
            Some(store),
            &turn_id,
            TurnEvent::AnswerDelta {
                text: "safe draft chunk".into(),
            },
            now + 11,
        )
        .await
        .expect("private DM allows streaming frame");

    // 4a. Mid-turn AuthStateChanged(AuthRequired) halts subsequent push_turn_event immediately.
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_r2_b2_auth_revoked",
            now + 12,
            InboundEvent::AuthStateChanged(AuthStateEvent {
                auth_state: AuthState::AuthRequired,
                write_policy: WritePolicy::Allowed,
                reason_code: Some("revoked".into()),
            }),
        ),
    )
    .await
    .unwrap();
    let auth_err =
        h.ch.live_turns()
            .push_turn_event_with_store(
                &bound,
                Some(store),
                &turn_id,
                TurnEvent::AnswerDelta {
                    text: "must not stream after auth revoked".into(),
                },
                now + 13,
            )
            .await
            .unwrap_err();
    assert_eq!(auth_err.code, ChannelErrorCode::AuthExpired);

    // Restore Ready auth, then verify `write_blocks` halts mid-turn streaming immediately.
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_r2_b2_auth_restored",
            now + 14,
            InboundEvent::AuthStateChanged(AuthStateEvent {
                auth_state: AuthState::Ready,
                write_policy: WritePolicy::Allowed,
                reason_code: None,
            }),
        ),
    )
    .await
    .unwrap();
    store
        .write(|w| {
            steve_channels::write_blocks::record(
                w,
                WS,
                &h.bot_con,
                &priv_space,
                BlockScope::Target,
                "blocked mid-turn",
                now + 15,
            )
        })
        .unwrap();
    let block_err =
        h.ch.live_turns()
            .push_turn_event_with_store(
                &bound,
                Some(store),
                &turn_id,
                TurnEvent::AnswerDelta {
                    text: "must not stream after write block".into(),
                },
                now + 16,
            )
            .await
            .unwrap_err();
    assert_eq!(block_err.code, ChannelErrorCode::WriteForbidden);

    // Lift write block, then downgrade space audience from Private to HasExternal -> halted!
    store
        .write(|w| steve_channels::write_blocks::lift_connection(w, &h.bot_con, true))
        .unwrap();
    store
        .write(|w| {
            space_v2::update_meta(
                w,
                WS,
                &priv_space,
                &space_v2::SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    external_boundary: ExternalBoundary::HasExternal,
                    members_complete: true,
                    member_count: Some(2),
                    human_member_count: Some(1),
                    bot_member_count: Some(1),
                    verified_conn: None,
                },
                steve_types::SpaceEventKind::Data,
                now + 17,
            )
        })
        .unwrap();
    let aud_err =
        h.ch.live_turns()
            .push_turn_event_with_store(
                &bound,
                Some(store),
                &turn_id,
                TurnEvent::AnswerDelta {
                    text: "must not stream after audience downgrade".into(),
                },
                now + 18,
            )
            .await
            .unwrap_err();
    assert_eq!(aud_err.code, ChannelErrorCode::WriteForbidden);
}

/// R2-B4 regression: `MemberListPage.complete` follows `chat_members.v1` semantics (intermediate
/// pages report `complete: false`, terminal page with `next_page_token: None` decides completeness;
/// terminal `false`, repeating cursor, or mid-pagination error fails closed).
#[tokio::test]
async fn r2_b4_multipage_member_list_aligns_with_chat_members_v1_semantics() {
    let h = setup_harness();
    let store = h.env.store();
    let now = h.ch.now();
    let remote_space = RemoteSpaceId::new("oc_b4_multipage");
    let base_fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    base_fake.upsert_space(
        SpaceMetadata {
            space_id: remote_space.clone(),
            kind: V2SpaceKind::Group,
            name: "Large Internal Group".into(),
            topic: None,
            avatar_url: None,
            avatar_asset_id: None,
            member_count: Some(3),
            human_member_count: Some(2),
            bot_member_count: Some(1),
            external_boundary: ExternalBoundary::InternalOnly,
            shared_space_key: None,
            archived: false,
            native_url: None,
        },
        Vec::new(),
        false,
    );
    let (space_id, _) =
        seed_space_and_msg(store, &h.bot_con, remote_space.as_str(), "om_mp_1", now);

    // Case A: Page 1 (`complete: false`, `next_page_token: Some("p2")`) + Page 2 (`complete: true`,
    // `next_page_token: None`) -> `members_complete = true`, `membership_verified_conn = Some`.
    let drv_ok = Arc::new(PaginatedMembersDriver::new(
        base_fake.clone(),
        vec![
            Ok(MemberListPage {
                members: vec![SpaceMember {
                    principal: PrincipalRef::human("u_mp_1", "Member 1"),
                    role: MemberRole::Owner,
                    joined_at: None,
                }],
                next_page_token: Some("p2".into()),
                complete: false,
            }),
            Ok(MemberListPage {
                members: vec![SpaceMember {
                    principal: PrincipalRef::human("u_mp_2", "Member 2"),
                    role: MemberRole::Member,
                    joined_at: None,
                }],
                next_page_token: None,
                complete: true,
            }),
        ],
    ));
    v2_session::register_v2_driver(&h.ch, WS, &h.bot_con, drv_ok, Duration::from_secs(5))
        .await
        .expect("register ok paginated driver");
    let completed =
        h.ch.sync_space_members_v2(WS, &h.bot_con, remote_space.as_str())
            .await
            .expect("sync ok multipage");
    assert!(
        completed,
        "intermediate page complete=false with terminal complete=true must verify multi-page space"
    );
    let row_ok = store
        .read(|r| channel_spaces::rows::get(r, &space_id))
        .unwrap()
        .unwrap();
    assert_eq!(
        row_ok.membership_verified_conn.as_deref(),
        Some(h.bot_con.as_str())
    );
    assert!(
        store
            .read(|r| space_v2::get_meta(r, &space_id))
            .unwrap()
            .unwrap()
            .members_complete
    );

    // Case B: Terminal page returns `complete: false` -> fail closed.
    let drv_incomplete = Arc::new(PaginatedMembersDriver::new(
        base_fake.clone(),
        vec![
            Ok(MemberListPage {
                members: vec![SpaceMember {
                    principal: PrincipalRef::human("u_mp_1", "Member 1"),
                    role: MemberRole::Owner,
                    joined_at: None,
                }],
                next_page_token: Some("p2".into()),
                complete: false,
            }),
            Ok(MemberListPage {
                members: vec![SpaceMember {
                    principal: PrincipalRef::human("u_mp_2", "Member 2"),
                    role: MemberRole::Member,
                    joined_at: None,
                }],
                next_page_token: None,
                complete: false,
            }),
        ],
    ));
    v2_session::register_v2_driver(
        &h.ch,
        WS,
        &h.bot_con,
        drv_incomplete,
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert!(
        !h.ch
            .sync_space_members_v2(WS, &h.bot_con, remote_space.as_str())
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .read(|r| channel_spaces::rows::get(r, &space_id))
            .unwrap()
            .unwrap()
            .membership_verified_conn,
        None
    );

    // Case C: Repeating cursor fails closed.
    let drv_loop = Arc::new(PaginatedMembersDriver::new(
        base_fake.clone(),
        vec![
            Ok(MemberListPage {
                members: vec![SpaceMember {
                    principal: PrincipalRef::human("u_mp_1", "Member 1"),
                    role: MemberRole::Owner,
                    joined_at: None,
                }],
                next_page_token: Some("p_loop".into()),
                complete: false,
            }),
            Ok(MemberListPage {
                members: vec![SpaceMember {
                    principal: PrincipalRef::human("u_mp_2", "Member 2"),
                    role: MemberRole::Member,
                    joined_at: None,
                }],
                next_page_token: Some("p_loop".into()),
                complete: true,
            }),
        ],
    ));
    v2_session::register_v2_driver(&h.ch, WS, &h.bot_con, drv_loop, Duration::from_secs(5))
        .await
        .unwrap();
    assert!(
        !h.ch
            .sync_space_members_v2(WS, &h.bot_con, remote_space.as_str())
            .await
            .unwrap()
    );
    assert!(
        !store
            .read(|r| space_v2::get_meta(r, &space_id))
            .unwrap()
            .unwrap()
            .members_complete
    );

    // Case D: Mid-pagination error fails closed.
    let drv_err = Arc::new(PaginatedMembersDriver::new(
        base_fake,
        vec![
            Ok(MemberListPage {
                members: vec![SpaceMember {
                    principal: PrincipalRef::human("u_mp_1", "Member 1"),
                    role: MemberRole::Owner,
                    joined_at: None,
                }],
                next_page_token: Some("p2".into()),
                complete: false,
            }),
            Err(ChannelError::rate_limited(Some(10))),
        ],
    ));
    v2_session::register_v2_driver(&h.ch, WS, &h.bot_con, drv_err, Duration::from_secs(5))
        .await
        .unwrap();
    assert!(
        !h.ch
            .sync_space_members_v2(WS, &h.bot_con, remote_space.as_str())
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .read(|r| channel_spaces::rows::get(r, &space_id))
            .unwrap()
            .unwrap()
            .membership_verified_conn,
        None
    );
}

/// R2-S2 regression: `SpaceUpdated(MetadataChanged, metadata: None)` MUST invalidate verification
/// fail-closed before member sync, and `clear_membership_verified_for_connection` MUST clear
/// `external_boundary = 'internal_only'` rows where `membership_verified_conn IS NULL`.
#[tokio::test]
async fn r2_s2_metadata_none_invalidates_and_disconnect_clears_unverified_internal_only_rows() {
    let h = setup_harness();
    let store = h.env.store();
    let now = h.ch.now();
    let remote_space = RemoteSpaceId::new("oc_r2_s2_meta_none");
    let (space_id, _) = seed_space_and_msg(store, &h.bot_con, remote_space.as_str(), "om_s2", now);
    store
        .write(|w| {
            space_v2::update_meta(
                w,
                WS,
                &space_id,
                &space_v2::SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    external_boundary: ExternalBoundary::InternalOnly,
                    members_complete: true,
                    member_count: Some(2),
                    human_member_count: Some(1),
                    bot_member_count: Some(1),
                    verified_conn: Some(&h.bot_con),
                },
                steve_types::SpaceEventKind::Data,
                now,
            )
        })
        .unwrap();

    // Driver fails follow-up `list_members` so verification can only stay cleared if invalidated upfront.
    let base_fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let failing_drv = Arc::new(PaginatedMembersDriver::new(
        base_fake,
        vec![Err(ChannelError::rate_limited(Some(10)))],
    ));
    let bound =
        v2_session::register_v2_driver(&h.ch, WS, &h.bot_con, failing_drv, Duration::from_secs(5))
            .await
            .unwrap();

    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_r2_s2_meta_none",
            now + 10,
            InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: remote_space,
                change: SpaceChangeKind::MetadataChanged,
                metadata: None,
            }),
        ),
    )
    .await
    .expect("MetadataChanged with None succeeds");
    let after_meta_none = store
        .read(|r| channel_spaces::rows::get(r, &space_id))
        .unwrap()
        .unwrap();
    assert_eq!(after_meta_none.membership_verified_conn, None);
    assert!(
        !store
            .read(|r| space_v2::get_meta(r, &space_id))
            .unwrap()
            .unwrap()
            .members_complete
    );

    // Seed a space with `external_boundary = InternalOnly` and `verified_conn = None`, then call
    // `clear_membership_verified_for_connection` -> must reset boundary to `Unknown`!
    store
        .write(|w| {
            space_v2::update_meta(
                w,
                WS,
                &space_id,
                &space_v2::SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    external_boundary: ExternalBoundary::InternalOnly,
                    members_complete: false,
                    member_count: Some(2),
                    human_member_count: None,
                    bot_member_count: Some(1),
                    verified_conn: None,
                },
                steve_types::SpaceEventKind::Data,
                now + 20,
            )?;
            registration::clear_membership_verified_for_connection(w, &h.bot_con, now + 30)?;
            Ok::<_, StoreError>(())
        })
        .unwrap();
    let after_clear = store
        .read(|r| space_v2::get_meta(r, &space_id))
        .unwrap()
        .unwrap();
    assert_eq!(after_clear.external_boundary, ExternalBoundary::Unknown);
}

/// R2-S3 regression: `ParticipationMode::Record` and `Attention::Quiet` block automated
/// writes (`ThreadAppend` / `ProactiveOutbox`) and `DelegatedUserProxy` writes while permitting
/// explicit manual `SendIntent` (`MatchingHubMode`).
#[tokio::test]
async fn r2_s3_reply_as_you_record_attention_quiet_and_muted_write_gates() {
    use steve_channels::outbound_v2::{WriteGateReason, enforce_write_gate_detailed};

    let h = setup_harness();
    let store = h.env.store();
    let now = h.ch.now();

    let (own_space, _) = seed_space_and_msg(store, &h.own_con, "oc_s3_own", "om_s3_own", now);
    let own_fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let own_hello = own_fake.hello().await.unwrap();
    let own_bound = h.ch.drivers().register(&h.own_con, own_fake, own_hello);

    // 1. ParticipationMode::Record blocks ThreadAppend (automated) and DelegatedUserProxy SendIntent,
    //    but permits manual SendIntent (`MatchingHubMode`).
    store
        .write(|w| {
            space_prefs::set_participation_mode(
                w,
                &own_space,
                steve_types::ParticipationMode::Record,
                true,
                1,
                now + 1,
            )
        })
        .unwrap();
    let cx_proxy = WriteGateCx {
        ws: WS,
        connection_id: &h.own_con,
        hub_space_id: &own_space,
        now_ms: now + 2,
        requirement: WriteGateRequirement::DelegatedUserProxy,
        text: Some("hi"),
    };
    assert_eq!(
        enforce_write_gate_detailed(WriteGatePath::ThreadAppend, store, &own_bound, &cx_proxy)
            .unwrap_err()
            .reason,
        WriteGateReason::SpaceRecordOnly
    );
    assert_eq!(
        enforce_write_gate_detailed(WriteGatePath::SendIntent, store, &own_bound, &cx_proxy)
            .unwrap_err()
            .reason,
        WriteGateReason::SpaceRecordOnly
    );
    let cx_manual = WriteGateCx {
        requirement: WriteGateRequirement::MatchingHubMode,
        ..cx_proxy
    };
    assert_eq!(
        enforce_write_gate(WriteGatePath::ThreadAppend, store, &own_bound, &cx_manual)
            .unwrap_err()
            .code,
        ChannelErrorCode::WriteForbidden
    );
    assert!(
        enforce_write_gate(WriteGatePath::SendIntent, store, &own_bound, &cx_manual).is_ok(),
        "manual user SendIntent must still work under ParticipationMode::Record"
    );

    // 2. Attention::Quiet blocks automated writes (`ThreadAppend`) while permitting manual `SendIntent`.
    store
        .write(|w| {
            space_prefs::set_participation_mode(
                w,
                &own_space,
                steve_types::ParticipationMode::Active,
                true,
                2,
                now + 3,
            )?;
            space_prefs::set(w, WS, &own_space, Preference::Attention("quiet"), now + 4)
        })
        .unwrap();
    assert_eq!(
        enforce_write_gate(WriteGatePath::ThreadAppend, store, &own_bound, &cx_proxy)
            .unwrap_err()
            .code,
        ChannelErrorCode::WriteForbidden
    );
    assert!(
        enforce_write_gate(WriteGatePath::SendIntent, store, &own_bound, &cx_manual).is_ok(),
        "manual SendIntent must still work under Attention::Quiet"
    );
}

/// Owner `/a` command turns on unverified internal/DM spaces (`members_incomplete` /
/// `ExternalBoundary::Unknown`) keep `AudienceScope::SpaceOnly` fail-closed while enabling
/// read-only `research` and live `cal.read`-gated `conv_calendar_scope` (scoped only to the
/// triggering connection and owner); non-owner `/a`, confirmed `HasExternal`, `cal.read` off,
/// `reauth`/`revoked`, and `Mode::Bot` all stay refused.
#[tokio::test]
async fn owner_command_in_unverified_v2_dm_enables_research_and_scopes_calendar_only() {
    use steve_channels::adapters::ext_ws::{self, ExtWs};
    use steve_channels::conversations::{
        CONV_CALENDAR_TOOLS_NOTE, CONV_EXTERNAL_AUDIT_NOTE, CONV_REGISTRY_TOOLS_NOTE,
        CONV_SPACE_ONLY_NOTE, CalendarCommandScope, CommandBoundary, CommandToolTier,
    };
    use steve_channels::disclosure::AudienceReason;
    use steve_store::channel_spaces::account_settings::{self, Mode};

    let core = Arc::new(FakeCore::default());
    let flow_setup = FlowSetup::new(core);
    let env = TestEnv::new(|r| {
        flow_setup.register(r);
        connections::register(r);
    });
    env.gateway.script("", r#"{"verdict":"safe","why":"ok"}"#);
    env.gateway.script("", r#"{"verdict":"safe","why":"ok"}"#);
    let keys = tempfile::tempdir().expect("tmp");
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).expect("keys")),
    );
    let fake = Arc::new(FakeChannel::new());
    let ext = Arc::new(ExtWs::new());
    let conns = Connections::builder(
        env.modules.clone(),
        vault,
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .provider(fake.clone())
    .provider(ext)
    .build();
    let flow = flow_setup
        .connections(conns.clone())
        .build(env.modules.clone(), Arc::new(LinearExecutor));
    struct StoreRecordingThread {
        store: Store,
        turns: Mutex<Vec<(String, Turn)>>,
    }
    impl Thread for StoreRecordingThread {
        fn say(
            &self,
            ws: &str,
            turn: Turn,
        ) -> Result<steve_channels::conversations::SayReceipt, String> {
            let id = self
                .store
                .messages()
                .add(ws, "me", &turn.text, None, &turn.meta, &turn.space)
                .map_err(|e| e.to_string())?;
            self.turns.lock().unwrap().push((id.clone(), turn));
            Ok(steve_channels::conversations::SayReceipt::accepted(id))
        }
    }
    let thread = Arc::new(StoreRecordingThread {
        store: env.store().clone(),
        turns: Mutex::new(Vec::new()),
    });
    let ch = Channels::builder(env.modules.clone(), conns.clone(), Arc::new(flow))
        .adapter(fake)
        .thread(thread.clone())
        .build();
    let store = env.store();
    let now = ch.now();

    let colleague_uid = "u_colleague_cmd";
    steve_store::testkit::channels::seed::people::seed_member_user(
        store,
        WS,
        colleague_uid,
        "Colleague",
    )
    .unwrap();
    let (own_con, im_only_con, owner_handle, peer_handle) = store
        .write(
            |w| -> steve_store::Result<(String, String, String, String)> {
                let me_party = steve_modules::contacts::service::ensure_base(w, &caller(WS, ME))
                    .expect("owner base party");
                let mut peer_new = steve_store::NewParty::new("contact", "Colleague", ME);
                peer_new.user_id = Some(colleague_uid.to_owned());
                let peer_party = w.contacts().insert(WS, &peer_new)?;

                let owner_handle = "ou_owner_cal_cmd".to_owned();
                let peer_handle = "ou_peer_cal_cmd".to_owned();
                let owner_v2_handle = format!("fake-realm-1:id:{owner_handle}");
                let peer_v2_handle = format!("fake-realm-1:id:{peer_handle}");
                steve_store::Systems(w).upsert_declared(
                    ext_ws::SYSTEM,
                    ext_ws::SYSTEM_LABEL,
                    "ext_ws",
                    now,
                )?;
                let owner_acc = steve_store::Accounts(w).insert(
                    WS,
                    &steve_store::account_rows::NewAccount {
                        system_id: ext_ws::SYSTEM.into(),
                        family: ext_ws::SYSTEM.into(),
                        party_id: me_party.id.clone(),
                        kind: "personal".into(),
                        handle: owner_v2_handle.clone(),
                        handle_display: owner_v2_handle,
                        display_name: "Owner".into(),
                        verified: true,
                        confidence: 1.0,
                        source: "connect".into(),
                        source_label: String::new(),
                    },
                )?;
                let _peer_acc = steve_store::Accounts(w).insert(
                    WS,
                    &steve_store::account_rows::NewAccount {
                        system_id: ext_ws::SYSTEM.into(),
                        family: ext_ws::SYSTEM.into(),
                        party_id: peer_party.id,
                        kind: "personal".into(),
                        handle: peer_v2_handle.clone(),
                        handle_display: peer_v2_handle,
                        display_name: "Colleague".into(),
                        verified: true,
                        confidence: 1.0,
                        source: "connect".into(),
                        source_label: String::new(),
                    },
                )?;
                let own_con = steve_store::uid("con");
                steve_store::Connections(w).insert(&steve_store::ConnRow {
                id: own_con.clone(),
                workspace_id: WS.into(),
                account_id: owner_acc.id,
                adapter: ext_ws::SYSTEM.into(),
                auth: "credential".into(),
                granted_scopes: Vec::new(),
                caps: vec![
                    "msg.receive".into(),
                    "msg.send_as_user".into(),
                    "cal.read".into(),
                ],
                disabled_caps: Vec::new(),
                credential_item: None,
                status: "ok".into(),
                health: steve_store::HealthState::default(),
                config: serde_json::json!({
                    "channel_messaging": true,
                    "connector": {
                        "version": 2,
                        "id": "feishu_cal_test",
                        "profiles": [{"id": "calendar.v1", "caps": ["cal.read"], "features": []}]
                    }
                }),
                last_sync: None,
                created_by: ME.into(),
                revision: 1,
                created: now,
                updated: now,
            })?;
                account_settings::initialize(
                    w,
                    WS,
                    &own_con,
                    Mode::Own.code(),
                    &serde_json::json!([]),
                    now,
                )?;

                let im_acc = steve_store::Accounts(w)
                    .insert(
                        WS,
                        &steve_store::account_rows::NewAccount {
                            system_id: FakeChannel::SYSTEM.into(),
                            family: "slack_user".into(),
                            party_id: me_party.id.clone(),
                            kind: "user".into(),
                            handle: "u_im_only_owner".into(),
                            handle_display: "Owner IM".into(),
                            display_name: "Owner IM".into(),
                            verified: true,
                            confidence: 1.0,
                            source: "test".into(),
                            source_label: "test".into(),
                        },
                    )?
                    .id;
                let im_only_con = steve_store::uid("con");
                steve_store::Connections(w).insert(&steve_store::ConnRow {
                    id: im_only_con.clone(),
                    workspace_id: WS.into(),
                    account_id: im_acc,
                    adapter: FakeChannel::ID.into(),
                    auth: "none".into(),
                    granted_scopes: Vec::new(),
                    caps: vec![
                        "msg.receive".into(),
                        "msg.send".into(),
                        "msg.send_as_user".into(),
                    ],
                    disabled_caps: Vec::new(),
                    credential_item: None,
                    status: "ok".into(),
                    health: steve_store::HealthState::default(),
                    config: serde_json::json!({}),
                    last_sync: None,
                    created_by: ME.into(),
                    revision: 1,
                    created: now,
                    updated: now,
                })?;
                account_settings::initialize(
                    w,
                    WS,
                    &im_only_con,
                    Mode::Own.code(),
                    &serde_json::json!([]),
                    now,
                )?;
                Ok((own_con, im_only_con, owner_handle, peer_handle))
            },
        )
        .unwrap();

    for cid in [&own_con, &im_only_con] {
        steve_store::testkit::channels::seed::connections::set_channel_trigger(
            store,
            &serde_json::json!({
                "on": true,
                "words": ["/a"],
                "where": ["*"],
                "who": ["*"],
                "reply": "thread",
                "mark": true
            })
            .to_string(),
            cid,
        )
        .unwrap();
    }

    let driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let bound = v2_session::register_v2_driver(&ch, WS, &own_con, driver, Duration::from_secs(5))
        .await
        .expect("register v2 own driver");

    // 1. Unverified v2 DM (`members_complete = false`, `ExternalBoundary::Unknown`, counts omitted):
    //    `evaluate_space_audience` MUST stay fail-closed (`SpaceOnly`, `MembersIncomplete`, 0).
    let remote_dm = RemoteSpaceId::new("oc_v2_self_dm");
    let InboundV2Outcome::SpaceSynced { space_id: dm_id } = inbound_v2::handle_envelope(
        &ch,
        WS,
        &bound,
        env_of(
            "ev_cmd_dm_sync",
            now + 1,
            InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: remote_dm.clone(),
                change: SpaceChangeKind::MetadataChanged,
                metadata: Some(SpaceMetadata {
                    space_id: remote_dm.clone(),
                    kind: V2SpaceKind::Direct,
                    name: String::new(),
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
                }),
            }),
        ),
    )
    .await
    .expect("dm space") else {
        panic!("expected SpaceSynced");
    };
    let aud = store
        .read(|r| {
            let row = channel_spaces::rows::get(r, &dm_id)?.unwrap();
            assert_eq!(row.kind, "dm");
            let (acc, _) = steve_channels::bindings::connection_account(r, WS, &own_con).unwrap();
            evaluate_space_audience(r, &row, &acc, ME, now + 2)
        })
        .unwrap();
    assert_eq!(aud.scope, AudienceScope::SpaceOnly);
    assert_eq!(aud.reason, AudienceReason::MembersIncomplete);
    assert_eq!(aud.expected_people, 0);

    // 2. Owner `/a` in that unverified v2 DM enables `research` while keeping `items=false, owner_only=false`.
    let (owner_turn, owner_turn_id) = match inbound_v2::handle_envelope(
        &ch,
        WS,
        &bound,
        env_of(
            "ev_cmd_owner_cal",
            now + 3,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    remote_dm.clone(),
                    PlatformMessageId::new("om_owner_cal_1"),
                ),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human(owner_handle, "Owner"),
                actor_origin: ActorOrigin::SelfManual,
                content: MessageContent::plain("/a 看下我今天的日程"),
                created_at: TimestampMs::new(now + 3),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: vec![],
                deleted: None,
            }),
        ),
    )
    .await
    .expect("owner /a")
    {
        InboundV2Outcome::StoredMessage { .. } => {
            let turns = thread.turns.lock().unwrap();
            assert_eq!(turns.len(), 1);
            let (ref id, ref turn) = turns[0];
            assert!(
                turn.research,
                "owner /a in unverified DM must enable research"
            );
            assert!(!turn.items, "items must stay fail-closed");
            assert!(!turn.owner_only, "owner_only must stay fail-closed");
            assert!(turn.start);
            assert!(turn.hands_on);
            assert_eq!(turn.user.as_deref(), Some(ME));
            (turn.space.clone(), id.clone())
        }
        other => panic!("unexpected outcome: {other:?}"),
    };
    assert_eq!(
        ch.conv_calendar_scope(WS, &owner_turn_id).unwrap(),
        Some(CalendarCommandScope {
            user_id: ME.into(),
            connection_id: own_con.clone(),
            allowed_connections: std::collections::HashSet::from([own_con.clone()]),
        })
    );
    let scope_on = ch
        .conv_command_tool_scope(WS, &owner_turn_id)
        .unwrap()
        .unwrap();
    assert_eq!(scope_on.tier, CommandToolTier::FullReadOnly);
    assert_eq!(scope_on.boundary, CommandBoundary::Unknown);
    assert!(!ch.conv_is_space_only_research(WS, &owner_turn_id).unwrap());
    let ctx_on = ch.conv_research_context(WS, &owner_turn, &owner_turn_id);
    assert!(ctx_on.contains(CONV_CALENDAR_TOOLS_NOTE));
    assert!(ctx_on.contains(CONV_REGISTRY_TOOLS_NOTE));
    assert!(ctx_on.contains(CONV_EXTERNAL_AUDIT_NOTE));

    // When Tier C switch is OFF, unverified DM stays fail-closed (R2a: SpaceOnly / MembersIncomplete).
    ch.set_allow_external_command_cross_source_tools(false);
    let scope_off = ch
        .conv_command_tool_scope(WS, &owner_turn_id)
        .unwrap()
        .unwrap();
    assert_eq!(scope_off.tier, CommandToolTier::SpaceOnly);
    assert!(ch.conv_is_space_only_research(WS, &owner_turn_id).unwrap());
    assert_eq!(ch.conv_calendar_scope(WS, &owner_turn_id).unwrap(), None);
    let ctx_off = ch.conv_research_context(WS, &owner_turn, &owner_turn_id);
    assert!(ctx_off.contains(CONV_SPACE_ONLY_NOTE));
    assert!(!ctx_off.contains(CONV_CALENDAR_TOOLS_NOTE));
    assert!(!ctx_off.contains(CONV_REGISTRY_TOOLS_NOTE));
    ch.set_allow_external_command_cross_source_tools(true);

    // 3. Disabling `cal.read`, or moving connection to `reauth` / `revoked`, revokes scope & note live.
    conns
        .patch(
            &caller(WS, ME),
            &own_con,
            None,
            Some(vec!["msg.receive".into(), "msg.send_as_user".into()]),
        )
        .unwrap();
    assert_eq!(ch.conv_calendar_scope(WS, &owner_turn_id).unwrap(), None);
    assert!(
        !ch.conv_research_context(WS, &owner_turn, &owner_turn_id)
            .contains(CONV_CALENDAR_TOOLS_NOTE)
    );
    conns
        .patch(
            &caller(WS, ME),
            &own_con,
            None,
            Some(vec![
                "msg.receive".into(),
                "msg.send_as_user".into(),
                "cal.read".into(),
            ]),
        )
        .unwrap();
    assert!(
        ch.conv_calendar_scope(WS, &owner_turn_id)
            .unwrap()
            .is_some()
    );

    for bad_status in ["reauth", "revoked"] {
        steve_store::testkit::channels::seed::connections::set_connection_status(
            store, &own_con, bad_status,
        )
        .unwrap();
        assert_eq!(
            ch.conv_calendar_scope(WS, &owner_turn_id).unwrap(),
            None,
            "status {bad_status} must revoke calendar scope"
        );
    }
    steve_store::testkit::channels::seed::connections::set_connection_status(store, &own_con, "ok")
        .unwrap();

    // 4. Non-owner `/a` in the same space stays `research = false` and gets `conv_calendar_scope == None`.
    inbound_v2::handle_envelope(
        &ch,
        WS,
        &bound,
        env_of(
            "ev_cmd_peer_cal",
            now + 6,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    remote_dm.clone(),
                    PlatformMessageId::new("om_peer_cal_1"),
                ),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human(peer_handle, "Colleague"),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("/a 看下我今天的日程"),
                created_at: TimestampMs::new(now + 6),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: vec![],
                deleted: None,
            }),
        ),
    )
    .await
    .expect("peer /a");
    let (peer_turn_id, peer_turn) = {
        let turns = thread.turns.lock().unwrap();
        assert_eq!(turns.len(), 2);
        turns[1].clone()
    };
    assert!(!peer_turn.research);
    assert!(!peer_turn.items);
    assert!(!peer_turn.start);
    assert_eq!(ch.conv_calendar_scope(WS, &peer_turn_id).unwrap(), None);

    // 5. Confirmed `HasExternal` v2 space: Tier C default-ON opens `FullReadOnly` with External
    //    boundary + disclosure audit; turning Tier C OFF drops to `SpaceOnly`.
    let remote_ext = RemoteSpaceId::new("oc_v2_ext_cmd");
    let InboundV2Outcome::SpaceSynced { space_id: _ext_id } = inbound_v2::handle_envelope(
        &ch,
        WS,
        &bound,
        env_of(
            "ev_cmd_ext_sync",
            now + 7,
            InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: remote_ext.clone(),
                change: SpaceChangeKind::Joined,
                metadata: Some(SpaceMetadata {
                    space_id: remote_ext.clone(),
                    kind: V2SpaceKind::Group,
                    name: "External".into(),
                    topic: None,
                    avatar_url: None,
                    avatar_asset_id: None,
                    member_count: Some(3),
                    human_member_count: Some(2),
                    bot_member_count: Some(1),
                    external_boundary: ExternalBoundary::HasExternal,
                    shared_space_key: None,
                    archived: false,
                    native_url: None,
                }),
            }),
        ),
    )
    .await
    .expect("ext space") else {
        panic!("expected SpaceSynced");
    };
    inbound_v2::handle_envelope(
        &ch,
        WS,
        &bound,
        env_of(
            "ev_cmd_ext_owner",
            now + 8,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    remote_ext,
                    PlatformMessageId::new("om_ext_owner_1"),
                ),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("ou_owner_cal_cmd", "Owner"),
                actor_origin: ActorOrigin::SelfManual,
                content: MessageContent::plain("/a 看下我今天的日程"),
                created_at: TimestampMs::new(now + 8),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: vec![],
                deleted: None,
            }),
        ),
    )
    .await
    .expect("ext owner /a");
    let (ext_turn_id, ext_turn) = {
        let turns = thread.turns.lock().unwrap();
        assert_eq!(turns.len(), 3);
        turns[2].clone()
    };
    assert!(ext_turn.research);
    assert!(!ext_turn.items);
    assert!(!ext_turn.owner_only);
    let ext_scope_on = ch
        .conv_command_tool_scope(WS, &ext_turn_id)
        .unwrap()
        .unwrap();
    assert_eq!(ext_scope_on.tier, CommandToolTier::FullReadOnly);
    assert_eq!(ext_scope_on.boundary, CommandBoundary::External);
    assert!(ch.conv_calendar_scope(WS, &ext_turn_id).unwrap().is_some());
    ch.set_allow_external_command_cross_source_tools(false);
    assert_eq!(
        ch.conv_command_tool_scope(WS, &ext_turn_id)
            .unwrap()
            .unwrap()
            .tier,
        CommandToolTier::SpaceOnly
    );
    assert!(ch.conv_is_space_only_research(WS, &ext_turn_id).unwrap());
    assert_eq!(ch.conv_calendar_scope(WS, &ext_turn_id).unwrap(), None);
    ch.set_allow_external_command_cross_source_tools(true);

    // 6. Connection without `cal.read` (`FakeChannel`) cannot pass `conv_calendar_scope`.
    let im_bound = v2_session::register_v2_driver(
        &ch,
        WS,
        &im_only_con,
        Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser)),
        Duration::from_secs(5),
    )
    .await
    .expect("im driver");
    let im_remote = RemoteSpaceId::new("oc_im_only_dm");
    let InboundV2Outcome::SpaceSynced { space_id: im_sp } = inbound_v2::handle_envelope(
        &ch,
        WS,
        &im_bound,
        env_of(
            "ev_im_sync",
            now + 9,
            InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: im_remote.clone(),
                change: SpaceChangeKind::MetadataChanged,
                metadata: Some(SpaceMetadata {
                    space_id: im_remote.clone(),
                    kind: V2SpaceKind::Direct,
                    name: "IM Only".into(),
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
                }),
            }),
        ),
    )
    .await
    .expect("im space") else {
        panic!("expected SpaceSynced");
    };
    let im_row = store
        .read(|r| channel_spaces::rows::get(r, &im_sp))
        .unwrap()
        .unwrap();
    assert_eq!(im_row.kind, "dm");
    inbound_v2::handle_envelope(
        &ch,
        WS,
        &im_bound,
        env_of(
            "ev_im_owner",
            now + 10,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    im_remote,
                    PlatformMessageId::new("om_im_owner_1"),
                ),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("u_im_only_owner", "Owner IM"),
                actor_origin: ActorOrigin::SelfManual,
                content: MessageContent::plain("/a 看下我今天的日程"),
                created_at: TimestampMs::new(now + 10),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: vec![],
                deleted: None,
            }),
        ),
    )
    .await
    .expect("im owner /a");
    let im_turn_id = {
        let turns = thread.turns.lock().unwrap();
        assert_eq!(turns.len(), 4);
        assert!(
            turns[3].1.research,
            "IM-only owner /a still gets IM research"
        );
        turns[3].0.clone()
    };
    assert_eq!(ch.conv_calendar_scope(WS, &im_turn_id).unwrap(), None);

    // 7. Mode::Bot message turn referencing a connection with `cal.read` is also refused.
    let me_party_id = store
        .read(|r| {
            steve_store::Contacts::new(r)
                .me(WS, ME)
                .map(|p| p.map(|p| p.id))
        })
        .unwrap()
        .unwrap();
    let bot_msg_id = store
        .messages()
        .add(
            WS,
            "me",
            "/a 看下我今天的日程",
            None,
            &serde_json::json!({
                "chan": {
                    "message": "cm_bot_check",
                    "space": im_sp,
                    "connection": own_con,
                    "mode": "bot",
                    "party": me_party_id,
                    "start": true,
                    "owner_only": false,
                    "command": true
                }
            }),
            &format!("chan:{dm_id}"),
        )
        .unwrap();
    assert_eq!(ch.conv_calendar_scope(WS, &bot_msg_id).unwrap(), None);

    // 8. Unverified v2 group (`ExternalBoundary::Unknown`, `members_complete = false`) stays
    //    fail-closed even for the owner's `/a` command.
    let remote_unverified_group = RemoteSpaceId::new("oc_v2_unverified_grp_cmd");
    let InboundV2Outcome::SpaceSynced {
        space_id: unverified_grp_id,
    } = inbound_v2::handle_envelope(
        &ch,
        WS,
        &bound,
        env_of(
            "ev_cmd_unverified_grp_sync",
            now + 11,
            InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: remote_unverified_group.clone(),
                change: SpaceChangeKind::Joined,
                metadata: Some(SpaceMetadata {
                    space_id: remote_unverified_group.clone(),
                    kind: V2SpaceKind::Group,
                    name: "Unverified Internal Group".into(),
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
                }),
            }),
        ),
    )
    .await
    .expect("unverified group")
    else {
        panic!("expected SpaceSynced");
    };
    let unverified_grp_row = store
        .read(|r| channel_spaces::rows::get(r, &unverified_grp_id))
        .unwrap()
        .unwrap();
    assert_eq!(unverified_grp_row.kind, "group");
    inbound_v2::handle_envelope(
        &ch,
        WS,
        &bound,
        env_of(
            "ev_cmd_unverified_grp_owner",
            now + 12,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    remote_unverified_group,
                    PlatformMessageId::new("om_unverified_grp_1"),
                ),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("ou_owner_cal_cmd", "Owner"),
                actor_origin: ActorOrigin::SelfManual,
                content: MessageContent::plain("/a 看下我今天的日程"),
                created_at: TimestampMs::new(now + 12),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: vec![],
                deleted: None,
            }),
        ),
    )
    .await
    .expect("unverified group owner /a");
    let (grp_turn_id, grp_turn) = {
        let turns = thread.turns.lock().unwrap();
        assert_eq!(turns.len(), 5);
        turns[4].clone()
    };
    assert!(
        grp_turn.research,
        "unverified group owner /a enables research (Tier C / Tier A)"
    );
    assert!(!grp_turn.items);
    assert!(!grp_turn.owner_only);
    let grp_scope_on = ch
        .conv_command_tool_scope(WS, &grp_turn_id)
        .unwrap()
        .unwrap();
    assert_eq!(grp_scope_on.tier, CommandToolTier::FullReadOnly);
    assert_eq!(grp_scope_on.boundary, CommandBoundary::Unknown);
    assert!(ch.conv_calendar_scope(WS, &grp_turn_id).unwrap().is_some());
    let grp_ctx_on =
        ch.conv_research_context(WS, &format!("chan:{unverified_grp_id}"), &grp_turn_id);
    assert!(grp_ctx_on.contains(CONV_CALENDAR_TOOLS_NOTE));
    assert!(grp_ctx_on.contains(CONV_EXTERNAL_AUDIT_NOTE));
    ch.set_allow_external_command_cross_source_tools(false);
    assert_eq!(
        ch.conv_command_tool_scope(WS, &grp_turn_id)
            .unwrap()
            .unwrap()
            .tier,
        CommandToolTier::SpaceOnly
    );
    assert!(ch.conv_is_space_only_research(WS, &grp_turn_id).unwrap());
    assert_eq!(ch.conv_calendar_scope(WS, &grp_turn_id).unwrap(), None);
    assert!(
        !ch.conv_research_context(WS, &format!("chan:{unverified_grp_id}"), &grp_turn_id)
            .contains(CONV_CALENDAR_TOOLS_NOTE)
    );
    ch.set_allow_external_command_cross_source_tools(true);

    // 9. Unverified v2 DM with a recorded non-owner human stays fail-closed on owner `/a` AND
    //    revokes earlier unverified DM calendar scope live.
    let remote_mixed_dm = RemoteSpaceId::new("oc_v2_mixed_dm_cmd");
    let InboundV2Outcome::SpaceSynced {
        space_id: mixed_dm_id,
    } = inbound_v2::handle_envelope(
        &ch,
        WS,
        &bound,
        env_of(
            "ev_cmd_mixed_dm_sync",
            now + 13,
            InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: remote_mixed_dm.clone(),
                change: SpaceChangeKind::MetadataChanged,
                metadata: Some(SpaceMetadata {
                    space_id: remote_mixed_dm.clone(),
                    kind: V2SpaceKind::Direct,
                    name: String::new(),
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
                }),
            }),
        ),
    )
    .await
    .expect("mixed dm space")
    else {
        panic!("expected SpaceSynced");
    };
    let mixed_dm_row = store
        .read(|r| channel_spaces::rows::get(r, &mixed_dm_id))
        .unwrap()
        .unwrap();
    assert_eq!(mixed_dm_row.kind, "dm");
    inbound_v2::handle_envelope(
        &ch,
        WS,
        &bound,
        env_of(
            "ev_cmd_mixed_dm_before_peer",
            now + 14,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    remote_mixed_dm.clone(),
                    PlatformMessageId::new("om_mixed_dm_before_1"),
                ),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("ou_owner_cal_cmd", "Owner"),
                actor_origin: ActorOrigin::SelfManual,
                content: MessageContent::plain("/a 看下我今天的日程"),
                created_at: TimestampMs::new(now + 14),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: vec![],
                deleted: None,
            }),
        ),
    )
    .await
    .expect("dm before peer owner /a");
    let (mixed_before_turn_id, mixed_before_turn) = {
        let turns = thread.turns.lock().unwrap();
        assert_eq!(turns.len(), 6);
        turns[5].clone()
    };
    assert!(mixed_before_turn.research);
    assert!(
        ch.conv_calendar_scope(WS, &mixed_before_turn_id)
            .unwrap()
            .is_some()
    );

    inbound_v2::handle_envelope(
        &ch,
        WS,
        &bound,
        env_of(
            "ev_cmd_dm_add_peer",
            now + 15,
            InboundEvent::MembershipChanged(MembershipEvent {
                space_id: remote_mixed_dm.clone(),
                change: MembershipChangeKind::Added,
                members: vec![SpaceMember {
                    principal: PrincipalRef::human("ou_peer_cal_cmd", "Colleague"),
                    role: MemberRole::Member,
                    joined_at: Some(TimestampMs::new(now + 15)),
                }],
                external_boundary: Some(ExternalBoundary::Unknown),
                member_count: None,
            }),
        ),
    )
    .await
    .expect("dm membership added");
    inbound_v2::handle_envelope(
        &ch,
        WS,
        &bound,
        env_of(
            "ev_cmd_dm_with_peer_owner",
            now + 16,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    remote_mixed_dm,
                    PlatformMessageId::new("om_dm_with_peer_1"),
                ),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("ou_owner_cal_cmd", "Owner"),
                actor_origin: ActorOrigin::SelfManual,
                content: MessageContent::plain("/a 看下我今天的日程"),
                created_at: TimestampMs::new(now + 16),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: vec![],
                deleted: None,
            }),
        ),
    )
    .await
    .expect("dm with peer owner /a");
    let (mixed_dm_turn_id, mixed_dm_turn) = {
        let turns = thread.turns.lock().unwrap();
        assert_eq!(turns.len(), 7);
        turns[6].clone()
    };
    assert!(
        mixed_dm_turn.research,
        "owner /a in mixed DM keeps Tier A/C read-only research with owner_only=false"
    );
    assert!(!mixed_dm_turn.items);
    assert!(!mixed_dm_turn.owner_only);
    // Both turns carry `Unknown` boundary (never `Private`); Tier C OFF revokes both to `SpaceOnly`.
    assert_eq!(
        ch.conv_command_tool_scope(WS, &mixed_before_turn_id)
            .unwrap()
            .unwrap()
            .boundary,
        CommandBoundary::Unknown
    );
    assert_eq!(
        ch.conv_command_tool_scope(WS, &mixed_dm_turn_id)
            .unwrap()
            .unwrap()
            .boundary,
        CommandBoundary::Unknown
    );
    ch.set_allow_external_command_cross_source_tools(false);
    assert_eq!(ch.conv_calendar_scope(WS, &mixed_dm_turn_id).unwrap(), None);
    assert_eq!(
        ch.conv_calendar_scope(WS, &mixed_before_turn_id).unwrap(),
        None,
        "when Tier C is OFF, unverified DM stays fail-closed on cross-source tools"
    );
    ch.set_allow_external_command_cross_source_tools(true);

    // 10. Mismatched `space.connection_id != chan.connection` is refused even when another owner
    //     connection holds `cal.read`.
    let mismatched_conn_msg_id = store
        .messages()
        .add(
            WS,
            "me",
            "/a 看下我今天的日程",
            None,
            &serde_json::json!({
                "chan": {
                    "message": "cm_mismatch_conn",
                    "space": im_sp,
                    "connection": own_con,
                    "mode": "self",
                    "party": me_party_id,
                    "start": true,
                    "owner_only": false,
                    "command": true
                }
            }),
            &format!("chan:{im_sp}"),
        )
        .unwrap();
    assert_eq!(
        ch.conv_calendar_scope(WS, &mismatched_conn_msg_id).unwrap(),
        None
    );
}

#[tokio::test]
async fn command_turn_audience_classification_and_tier_c_audit_follow_disclosure_truth() {
    use steve_channels::conversations::{CommandBoundary, CommandToolTier};
    use steve_store::channel_spaces::{
        account_settings::{self, Mode},
        registration, v2 as space_v2,
    };

    let core = Arc::new(FakeCore::default());
    let flow_setup = FlowSetup::new(core);
    let env = TestEnv::new(|r| {
        flow_setup.register(r);
        connections::register(r);
    });
    env.gateway.script("", r#"{"verdict":"safe","why":"ok"}"#);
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
    let store = env.store();
    let now = ch.now();

    let (conn_id, own_acc_id) =
        FakeChannel::seed_connection(store, &caller(WS, ME), Some("u_aud")).expect("own conn");
    let me_party_id = store
        .write(|w| {
            let me = steve_modules::contacts::service::ensure_base(w, &caller(WS, ME))
                .expect("owner base party");
            account_settings::initialize(
                w,
                WS,
                &conn_id,
                Mode::Own.code(),
                &serde_json::json!([]),
                now,
            )?;
            Ok::<_, steve_store::StoreError>(me.id)
        })
        .unwrap();
    let seed_dm = |ext: &str,
                   verified_conn: Option<&str>,
                   boundary: ExternalBoundary,
                   members_complete: bool,
                   human_member_count: Option<u32>,
                   bot_member_count: Option<u32>,
                   member_count: i64,
                   bot_count: Option<i64>|
     -> String {
        let sp = store
            .write(|w| -> steve_store::Result<String> {
                registration::create(
                    w,
                    &registration::Space {
                        ws: WS,
                        system: FakeChannel::SYSTEM,
                        connection: &conn_id,
                        kind: "dm",
                        external: ext,
                        name: "",
                        member_count,
                        bot_count,
                        membership_verified_conn: verified_conn,
                        has_external: false,
                        disclosure: "internal",
                        participation_mode: steve_types::ParticipationMode::Active,
                        platform: Some("fake"),
                        now,
                    },
                )?;
                let sp = steve_store::channel_spaces::rows::by_chat(w, WS, ext)?
                    .into_iter()
                    .find(|s| s.connection_id == conn_id)
                    .unwrap()
                    .id;
                let update = space_v2::SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    external_boundary: boundary,
                    members_complete,
                    member_count: u32::try_from(member_count).ok(),
                    human_member_count,
                    bot_member_count,
                    verified_conn,
                };
                space_v2::update_meta(w, WS, &sp, &update, steve_types::SpaceEventKind::Data, now)?;
                Ok(sp)
            })
            .unwrap();
        let conv = format!("chan:{sp}");
        store
            .messages()
            .add(
                WS,
                "me",
                "/a 测试受众判断",
                None,
                &serde_json::json!({
                    "chan": {
                        "message": format!("cm_{ext}"),
                        "space": sp,
                        "connection": conn_id,
                        "mode": "self",
                        "party": me_party_id,
                        "start": true,
                        "owner_only": false,
                        "command": true
                    }
                }),
                &conv,
            )
            .unwrap()
    };

    // R2a: Empty `people` with `members_complete = false` -> Unknown, owner_only=false, OFF -> SpaceOnly.
    let orig_empty = seed_dm(
        "dm_empty_people",
        None,
        ExternalBoundary::Unknown,
        false,
        None,
        None,
        0,
        None,
    );
    // R2a: `member_count = 2, bot_count = 0` with only owner recorded -> Incomplete -> Unknown, owner_only=false.
    let orig_two_only_owner = seed_dm(
        "dm_two_incomplete",
        Some(&conn_id),
        ExternalBoundary::InternalOnly,
        true,
        Some(2),
        Some(0),
        2,
        Some(0),
    );
    // R2b: Foreign bot (`bot_count = Some(1)`) or missing `bot_count` in DM -> Unknown, owner_only=false.
    let orig_foreign_bot = seed_dm(
        "dm_foreign_bot",
        Some(&conn_id),
        ExternalBoundary::InternalOnly,
        true,
        Some(1),
        Some(1),
        2,
        Some(1),
    );
    let orig_none_bot = seed_dm(
        "dm_none_bot",
        None,
        ExternalBoundary::InternalOnly,
        false,
        Some(1),
        None,
        1,
        None,
    );
    // Verified 1-human self-DM (`members_complete = true`, `human_member_count = 1`, `bot_member_count = 0`, owner recorded).
    let orig_priv = seed_dm(
        "dm_verified_self",
        Some(&conn_id),
        ExternalBoundary::InternalOnly,
        true,
        Some(1),
        Some(0),
        1,
        Some(0),
    );
    // Record owner membership on `dm_two_incomplete`, `dm_foreign_bot`, and `dm_verified_self`.
    store
        .write(|w| {
            for ext in ["dm_two_incomplete", "dm_foreign_bot", "dm_verified_self"] {
                let sp = steve_store::channel_spaces::rows::by_chat(w, WS, ext)?
                    .into_iter()
                    .find(|s| s.connection_id == conn_id)
                    .unwrap()
                    .id;
                steve_store::channel_spaces::members::add(w, WS, &sp, &own_acc_id, "member", now)?;
            }
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    for (label, orig) in [
        ("empty_people", &orig_empty),
        ("two_only_owner", &orig_two_only_owner),
        ("foreign_bot", &orig_foreign_bot),
        ("missing_bot_count", &orig_none_bot),
    ] {
        let on = ch.conv_command_tool_scope(WS, orig).unwrap().unwrap();
        assert!(!on.owner_only, "{label} must NEVER be owner_only");
        assert_eq!(on.boundary, CommandBoundary::Unknown, "{label}");
        assert_eq!(on.tier, CommandToolTier::FullReadOnly, "{label}");
    }
    ch.set_allow_external_command_cross_source_tools(false);
    for (label, orig) in [
        ("empty_people", &orig_empty),
        ("two_only_owner", &orig_two_only_owner),
        ("foreign_bot", &orig_foreign_bot),
        ("missing_bot_count", &orig_none_bot),
    ] {
        let off = ch.conv_command_tool_scope(WS, orig).unwrap().unwrap();
        assert_eq!(off.tier, CommandToolTier::SpaceOnly, "{label} OFF");
    }
    ch.set_allow_external_command_cross_source_tools(true);

    let priv_scope = ch.conv_command_tool_scope(WS, &orig_priv).unwrap().unwrap();
    assert!(priv_scope.owner_only);
    assert_eq!(priv_scope.boundary, CommandBoundary::Private);
    assert_eq!(priv_scope.tier, CommandToolTier::FullReadOnly);
}

#[tokio::test]
async fn command_im_history_e2e_pages_1050_remote_messages_backfill_and_forwards() {
    use steve_channel_api::{
        ContentBlock, ContentProvenance, ForwardExpandRef, ForwardedBundle, ForwardedItem,
        MessageContent,
    };
    use steve_channels::adapters::ext_ws::ExtWs;
    use steve_channels::im_conv_mcp::{HISTORY, Scope, call};
    use steve_store::channel_spaces::account_settings::{self, Mode};

    let core = Arc::new(FakeCore::default());
    let flow_setup = FlowSetup::new(core);
    let env = TestEnv::new(|r| {
        flow_setup.register(r);
        connections::register(r);
    });
    env.gateway.script("", r#"{"verdict":"safe","why":"ok"}"#);
    let keys = tempfile::tempdir().expect("tmp");
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).expect("keys")),
    );
    let ext = Arc::new(ExtWs::new());
    let conns = Connections::builder(
        env.modules.clone(),
        vault,
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .provider(ext.clone())
    .build();
    let flow = flow_setup
        .connections(conns.clone())
        .build(env.modules.clone(), Arc::new(LinearExecutor));

    struct CountingThread {
        store: Store,
        turns: Mutex<Vec<String>>,
    }
    impl steve_channels::conversations::Thread for CountingThread {
        fn say(
            &self,
            ws: &str,
            turn: steve_channels::conversations::Turn,
        ) -> Result<steve_channels::conversations::SayReceipt, String> {
            let id = self
                .store
                .messages()
                .add(ws, "me", &turn.text, None, &turn.meta, &turn.space)
                .map_err(|e| e.to_string())?;
            self.turns.lock().unwrap().push(id.clone());
            Ok(steve_channels::conversations::SayReceipt::accepted(id))
        }
    }

    let thread = Arc::new(CountingThread {
        store: env.store().clone(),
        turns: Mutex::new(Vec::new()),
    });
    let ch = Channels::builder(env.modules.clone(), conns.clone(), Arc::new(flow))
        .adapter(ext)
        .thread(thread.clone())
        .build();
    let store = env.store();
    let total = 1050usize;
    let now = ch.now();
    let base_ms = now - (total as i64) * 1_000 - 10_000;
    let me_id = ME.to_string();

    let (conn_id, _owner_party_id) = store
        .write(|w| -> steve_store::Result<(String, String)> {
            let me_party = steve_modules::contacts::service::ensure_base(w, &caller(WS, ME))
                .expect("owner base party");
            steve_store::Systems(w).upsert_declared(
                steve_channels::adapters::ext_ws::SYSTEM,
                steve_channels::adapters::ext_ws::SYSTEM_LABEL,
                "ext_ws",
                now,
            )?;
            let acc = steve_store::Accounts(w).insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: steve_channels::adapters::ext_ws::SYSTEM.into(),
                    family: steve_channels::adapters::ext_ws::SYSTEM.into(),
                    party_id: me_party.id.clone(),
                    kind: "personal".into(),
                    handle: "fake-realm-1:id:ou_owner".into(),
                    handle_display: "fake-realm-1:id:ou_owner".into(),
                    display_name: "Owner".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: String::new(),
                },
            )?;
            let cid = steve_store::uid("con");
            steve_store::Connections(w).insert(&steve_store::ConnRow {
                id: cid.clone(),
                workspace_id: WS.into(),
                account_id: acc.id,
                adapter: "ext_ws".into(),
                auth: "credential".into(),
                granted_scopes: Vec::new(),
                caps: vec!["msg.receive".into(), "msg.send_as_user".into()],
                disabled_caps: Vec::new(),
                credential_item: None,
                status: "ok".into(),
                health: steve_store::HealthState::default(),
                config: serde_json::json!({"channel_messaging": true}),
                last_sync: None,
                created_by: me_id.clone(),
                revision: 1,
                created: now,
                updated: now,
            })?;
            account_settings::initialize(
                w,
                WS,
                &cid,
                Mode::Own.code(),
                &serde_json::json!([]),
                now,
            )?;
            Ok((cid, me_party.id))
        })
        .unwrap();

    steve_store::testkit::channels::seed::connections::set_channel_trigger(
        store,
        &serde_json::json!({
            "on": true, "words": ["/a"], "where": ["*"], "who": ["me"], "reply": "thread", "mark": true
        })
        .to_string(),
        &conn_id,
    )
    .unwrap();

    let driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    driver.set_self_principal(PrincipalRef::human("ou_owner", "Owner"));
    let mut caps_no_expand = CapabilityProfile::DelegatedUser.capabilities();
    if let steve_channel_api::CapabilityState::Available { ref mut spec, .. } =
        caps_no_expand.history
    {
        spec.supports_forward_expand = false;
    }
    driver.set_capabilities(caps_no_expand.clone());
    let bound =
        v2_session::register_v2_driver(&ch, WS, &conn_id, driver.clone(), Duration::from_secs(5))
            .await
            .expect("v2 driver");

    let remote_sp = RemoteSpaceId::new("oc_hist_1050");
    let space_meta = SpaceMetadata {
        space_id: remote_sp.clone(),
        kind: V2SpaceKind::Group,
        name: "1050-msg Group".into(),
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
    driver.upsert_space(
        space_meta.clone(),
        vec![
            SpaceMember {
                principal: PrincipalRef::human("ou_owner", "Owner"),
                role: MemberRole::Owner,
                joined_at: None,
            },
            SpaceMember {
                principal: PrincipalRef::human("ou_peer", "李雷"),
                role: MemberRole::Member,
                joined_at: None,
            },
        ],
        true,
    );
    let InboundV2Outcome::SpaceSynced { space_id } = inbound_v2::handle_envelope(
        &ch,
        WS,
        &bound,
        env_of(
            "ev_hist_sp",
            now,
            InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: remote_sp.clone(),
                change: SpaceChangeKind::Joined,
                metadata: Some(space_meta),
            }),
        ),
    )
    .await
    .unwrap() else {
        panic!("expected SpaceSynced");
    };

    // Seed 1,050 remote messages in FakeChannelDriver including a 12-message same-ms burst (idx 500..512).
    // Only the newest 20 (idx 1030..1050) are delivered as initial local SQLite messages.
    let burst_ts = base_ms + 500_000;
    for idx in 0..total {
        let ts = if (500..512).contains(&idx) {
            burst_ts
        } else {
            base_ms + (idx as i64) * 1_000
        };
        let pid = format!("om_h_{idx:04}");
        let content = if idx == 42 {
            MessageContent::from_blocks(
                vec![ContentBlock::ForwardedBundle {
                    bundle: ForwardedBundle {
                        title: Some("合并转发标题".into()),
                        item_count: 1,
                        items: vec![ForwardedItem {
                            sender: PrincipalRef::human("ou_peer_f", "王五"),
                            created_at: TimestampMs::new(ts),
                            content: MessageContent::plain("FORWARDED_INLINE_BODY"),
                        }],
                        expand_ref: None,
                        native_url: None,
                    },
                }],
                ContentProvenance::default(),
            )
        } else if idx == 43 {
            MessageContent::from_blocks(
                vec![ContentBlock::ForwardedBundle {
                    bundle: ForwardedBundle {
                        title: Some("待展开转发".into()),
                        item_count: 1,
                        items: Vec::new(),
                        expand_ref: Some(ForwardExpandRef::new("fwd_exp_43")),
                        native_url: None,
                    },
                }],
                ContentProvenance::default(),
            )
        } else {
            MessageContent::plain(format!("HIST_TAG_{idx:04}"))
        };
        let ev = MessageCreatedEvent {
            locator: MessageLocator::from_platform(
                remote_sp.clone(),
                PlatformMessageId::new(pid.clone()),
            ),
            thread_id: None,
            root_locator: None,
            reply_to: None,
            sender: PrincipalRef::human("ou_peer", "李雷"),
            actor_origin: ActorOrigin::Peer,
            content,
            created_at: TimestampMs::new(ts),
            edited_at: None,
            mentions_self: false,
            is_backfill: false,
            reactions: vec![],
            deleted: None,
        };
        driver.seed_history_message(ev.clone());
        if idx >= total - 20 {
            inbound_v2::handle_envelope(
                &ch,
                WS,
                &bound,
                env_of(
                    &format!("ev_in_{idx}"),
                    now,
                    InboundEvent::MessageCreated(ev),
                ),
            )
            .await
            .unwrap();
        }
    }
    driver.seed_forward(
        ForwardExpandRef::new("fwd_exp_43"),
        ForwardedBundle {
            title: Some("展开后的合并转发".into()),
            item_count: 1,
            items: vec![ForwardedItem {
                sender: PrincipalRef::human("ou_peer_f2", "赵六"),
                created_at: TimestampMs::new(base_ms + 43_000),
                content: MessageContent::plain("EXPANDED_FORWARD_SECRET_LINE"),
            }],
            expand_ref: None,
            native_url: None,
        },
    );

    // Owner `/a` triggers 1 turn in the group.
    let cmd_ts = now + 5_000;
    let cmd_outcome = inbound_v2::handle_envelope(
        &ch,
        WS,
        &bound,
        env_of(
            "ev_hist_cmd",
            cmd_ts,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    remote_sp.clone(),
                    PlatformMessageId::new("om_hist_cmd"),
                ),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("ou_owner", "Owner"),
                actor_origin: ActorOrigin::SelfManual,
                content: MessageContent::plain("/a 总结这 1050 条消息"),
                created_at: TimestampMs::new(cmd_ts),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: vec![],
                deleted: None,
            }),
        ),
    )
    .await
    .unwrap();
    assert!(
        matches!(cmd_outcome, InboundV2Outcome::StoredMessage { .. }),
        "expected StoredMessage for owner /a, got {cmd_outcome:?}"
    );
    let turns_before = thread.turns.lock().unwrap().len();
    assert_eq!(turns_before, 1);

    let scope = Scope {
        ws: WS.into(),
        space_id: space_id.clone(),
        owner_only: false,
        viewer_user: Some(ME.into()),
    };

    // Unknown/foreign `space` arg is refused.
    assert!(
        call(
            &ch,
            &scope,
            HISTORY,
            &serde_json::json!({"space": "spc_other"})
        )
        .await
        .is_err()
    );

    // Page backward with `limit: 200` until end marker -> recovers all 1,050 unique remote messages
    // including the same-ms burst, with inline ForwardedBundle + unexpanded fallback note.
    let mut seen_indices = std::collections::BTreeSet::new();
    let mut saw_unexpanded_forward = false;
    let mut before: Option<String> = None;
    let mut remote_page_token: Option<String> = None;
    let mut pages = 0usize;
    loop {
        pages += 1;
        let mut args = serde_json::json!({"limit": 200});
        if let Some(ref b) = before {
            args["before"] = serde_json::json!(b);
        }
        if let Some(ref t) = remote_page_token {
            args["remote_page_token"] = serde_json::json!(t);
        }
        let ans = call(&ch, &scope, HISTORY, &args).await.unwrap();
        assert!(
            pages < 60,
            "infinite paging loop detected: seen={} before={before:?} token={remote_page_token:?} ans=\n{}",
            seen_indices.len(),
            ans.text
        );
        for line in ans.text.lines() {
            if let Some(pos) = line.find("HIST_TAG_") {
                let code = &line[pos + "HIST_TAG_".len()..pos + "HIST_TAG_".len() + 4];
                let idx: usize = code.parse().unwrap();
                assert!(
                    seen_indices.insert(idx),
                    "duplicate index {idx} returned across history pages"
                );
            }
            if line.contains("FORWARDED_INLINE_BODY") {
                assert!(seen_indices.insert(42));
            }
            if line.contains("待展开转发") {
                assert!(seen_indices.insert(43));
                saw_unexpanded_forward = line.contains("插件暂未提供展开内容");
            }
        }
        let next_before = ans
            .text
            .split("before=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .map(str::to_string);
        let next_token = ans
            .text
            .split("remote_page_token=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .map(str::to_string);
        if next_before.is_none() || ans.text.contains("已到本会话最早可见消息") {
            break;
        }
        before = next_before;
        remote_page_token = next_token;
    }
    assert_eq!(
        seen_indices.len(),
        total,
        "missing indices across 1050 history messages (got {})",
        seen_indices.len()
    );
    assert!(saw_unexpanded_forward);
    assert!(driver.history_call_count() > 0);
    // Backfill must never fire extra trigger/reply turns.
    assert_eq!(thread.turns.lock().unwrap().len(), turns_before);

    // Pass 2: under `#1050` OP-1, Pass 1's token-driven exhausted fetch did not poison the shared
    // `page_token: None` exhausted cache. Interior SQLite pages use 0 RPCs; the oldest-boundary
    // page uses 1 clean no-token RPC to confirm exhaustion and warm `slot.exhausted`, after which
    // Pass 3 serves the entire synced range from SQLite with 0 extra RPCs.
    let rpcs_after_pass1 = driver.history_call_count();
    for pass in [2u8, 3u8] {
        let mut seen = std::collections::BTreeSet::new();
        let mut before_p: Option<String> = None;
        let mut remote_token_p: Option<String> = None;
        for _ in 0..60 {
            let mut args = serde_json::json!({"limit": 200});
            if let Some(ref b) = before_p {
                args["before"] = serde_json::json!(b);
            }
            if let Some(ref t) = remote_token_p {
                args["remote_page_token"] = serde_json::json!(t);
            }
            let ans = call(&ch, &scope, HISTORY, &args).await.unwrap();
            for line in ans.text.lines() {
                if let Some(pos) = line.find("HIST_TAG_") {
                    let code = &line[pos + "HIST_TAG_".len()..pos + "HIST_TAG_".len() + 4];
                    let idx: usize = code.parse().unwrap();
                    seen.insert(idx);
                } else if line.contains("FORWARDED_INLINE_BODY") {
                    seen.insert(42);
                } else if line.contains("待展开转发") {
                    seen.insert(43);
                }
            }
            let next_before = ans
                .text
                .split("before=\"")
                .nth(1)
                .and_then(|s| s.split('"').next())
                .map(str::to_string);
            let next_token = ans
                .text
                .split("remote_page_token=\"")
                .nth(1)
                .and_then(|s| s.split('"').next())
                .map(str::to_string);
            if next_before.is_none() || ans.text.contains("已到本会话最早可见消息") {
                break;
            }
            before_p = next_before;
            remote_token_p = next_token;
        }
        assert_eq!(seen.len(), total, "pass {pass} missing indices");
        assert_eq!(
            driver.history_call_count(),
            rpcs_after_pass1 + 1,
            "pass {pass}: OP-1 warms no-token exhausted cache on pass 2 (+1 RPC) and pass 3 must serve from SQLite with 0 extra RPCs"
        );
    }

    // Verify all 1,050+ synced messages are stored locally in `chan_messages` and triggered 0 rules.
    let local_count = store
        .read(|r| steve_store::channel_message_repo::history::page_before(r, &space_id, None, 2000))
        .unwrap()
        .len();
    assert!(
        local_count >= total,
        "expected >=1050 stored rows in chan_messages after paging, got {local_count}"
    );

    // Enabling `supports_forward_expand` lets `steve_im_history` expand `ForwardExpandRef` live.
    let mut caps_expand = caps_no_expand;
    if let steve_channel_api::CapabilityState::Available { ref mut spec, .. } = caps_expand.history
    {
        spec.supports_forward_expand = true;
    }
    bound.update_capabilities(caps_expand.clone());
    driver.set_capabilities(caps_expand);
    let forward_ts = base_ms + 43_500;
    let expanded_page = call(
        &ch,
        &scope,
        HISTORY,
        &serde_json::json!({"before": format!("{forward_ts}:z"), "limit": 5}),
    )
    .await
    .unwrap();
    assert!(
        expanded_page.text.contains("EXPANDED_FORWARD_SECRET_LINE"),
        "supports_forward_expand=true should render expanded forward items:\n{}",
        expanded_page.text
    );
}

#[derive(Default)]
struct WarnCapture {
    entries: Mutex<Vec<(Option<String>, Option<String>)>>,
}

struct WarnFieldVisitor {
    reason: Option<String>,
    detail: Option<String>,
}

impl tracing::field::Visit for WarnFieldVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "reason" && self.reason.is_none() {
            self.reason = Some(format!("{value:?}").trim_matches('"').to_string());
        } else if field.name() == "detail" && self.detail.is_none() {
            self.detail = Some(format!("{value:?}").trim_matches('"').to_string());
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "reason" {
            self.reason = Some(value.to_string());
        } else if field.name() == "detail" {
            self.detail = Some(value.to_string());
        }
    }
}

struct WarnSubscriber(Arc<WarnCapture>);

impl tracing::Subscriber for WarnSubscriber {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::WARN
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() <= tracing::Level::WARN {
            let mut visitor = WarnFieldVisitor {
                reason: None,
                detail: None,
            };
            event.record(&mut visitor);
            if visitor.reason.is_some() || visitor.detail.is_some() {
                self.0
                    .entries
                    .lock()
                    .unwrap()
                    .push((visitor.reason, visitor.detail));
            }
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}
    fn exit(&self, _span: &tracing::span::Id) {}
}

type LocalMetricCounts =
    Arc<Mutex<std::collections::BTreeMap<(String, Vec<(String, String)>), u64>>>;

struct LocalCounterHandle {
    counts: LocalMetricCounts,
    key: (String, Vec<(String, String)>),
}

impl metrics::CounterFn for LocalCounterHandle {
    fn increment(&self, value: u64) {
        *self
            .counts
            .lock()
            .unwrap()
            .entry(self.key.clone())
            .or_insert(0) += value;
    }

    fn absolute(&self, value: u64) {
        self.counts.lock().unwrap().insert(self.key.clone(), value);
    }
}

#[derive(Clone, Default)]
struct LocalMetricRecorder {
    counts: LocalMetricCounts,
}

impl metrics::Recorder for LocalMetricRecorder {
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
        let mut labels: Vec<(String, String)> = key
            .labels()
            .map(|l| (l.key().to_owned(), l.value().to_owned()))
            .collect();
        labels.sort();
        metrics::Counter::from_arc(Arc::new(LocalCounterHandle {
            counts: self.counts.clone(),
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

fn local_metric_count(counts: &LocalMetricCounts, path: &str, result: &str) -> u64 {
    let mut labels = vec![
        ("path".to_string(), path.to_string()),
        ("result".to_string(), result.to_string()),
    ];
    labels.sort();
    counts
        .lock()
        .unwrap()
        .get(&("steve_channel_v2_write_gate_total".to_string(), labels))
        .copied()
        .unwrap_or(0)
}

#[tokio::test]
async fn enforce_write_gate_detailed_records_reasons_logs_metrics_and_owner_command_precedence() {
    use steve_channels::outbound_v2::{WriteGateReason, enforce_write_gate_detailed};

    let h = setup_harness();
    let store = h.env.store();
    let now = h.ch.now();

    let (own_space, _) = seed_space_and_msg(store, &h.own_con, "oc_det_own", "om_det_own", now);
    // Second distinct space triggers DisclosureBlocked when mentioned in a non-Private space.
    store
        .write(|w| {
            registration::create(
                w,
                &registration::Space {
                    ws: WS,
                    system: FakeChannel::SYSTEM,
                    connection: &h.own_con,
                    kind: "group",
                    external: "oc_det_secret",
                    name: "ConfidentialProjectAlpha",
                    member_count: 3,
                    bot_count: Some(1),
                    membership_verified_conn: None,
                    has_external: false,
                    disclosure: "internal",
                    participation_mode: steve_types::ParticipationMode::Active,
                    platform: Some("example"),
                    now: now + 1,
                },
            )
        })
        .unwrap();

    let own_fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let own_hello = own_fake.hello().await.unwrap();
    let own_bound =
        h.ch.drivers()
            .register(&h.own_con, own_fake.clone(), own_hello);

    let recorder = LocalMetricRecorder::default();
    let counts = recorder.counts.clone();
    let warn_capture = Arc::new(WarnCapture::default());
    let subscriber = WarnSubscriber(warn_capture.clone());

    tracing::subscriber::with_default(subscriber, || {
        metrics::with_local_recorder(&recorder, || {
            // 1. ParticipationMode::Off blocks MatchingHubMode, DelegatedUserProxy, and ThreadAppend,
            //    while permitting SendIntent + OwnerCommand.
            store
                .write(|w| {
                    space_prefs::set_participation_mode(
                        w,
                        &own_space,
                        steve_types::ParticipationMode::Off,
                        true,
                        1,
                        now + 2,
                    )
                })
                .unwrap();

            for (path, req) in [
                (
                    WriteGatePath::SendIntent,
                    WriteGateRequirement::MatchingHubMode,
                ),
                (
                    WriteGatePath::SendIntent,
                    WriteGateRequirement::DelegatedUserProxy,
                ),
                (
                    WriteGatePath::ThreadAppend,
                    WriteGateRequirement::DelegatedUserProxy,
                ),
            ] {
                let err = enforce_write_gate_detailed(
                    path,
                    store,
                    &own_bound,
                    &WriteGateCx {
                        ws: WS,
                        connection_id: &h.own_con,
                        hub_space_id: &own_space,
                        now_ms: now + 3,
                        requirement: req,
                        text: Some("normal text"),
                    },
                )
                .unwrap_err();
                assert_eq!(err.reason, WriteGateReason::SpaceOff);
                assert!(err.user_message().contains("[hub_write_gate space_off]"));
            }
            assert_eq!(local_metric_count(&counts, "send_intent", "space_off"), 2);
            assert_eq!(local_metric_count(&counts, "thread_append", "space_off"), 1);

            let ok_hello = enforce_write_gate_detailed(
                WriteGatePath::SendIntent,
                store,
                &own_bound,
                &WriteGateCx {
                    ws: WS,
                    connection_id: &h.own_con,
                    hub_space_id: &own_space,
                    now_ms: now + 4,
                    requirement: WriteGateRequirement::OwnerCommand,
                    text: Some("owner /a reply"),
                },
            )
            .expect("OwnerCommand allowed when participation_mode=off");
            assert_eq!(ok_hello.auth_state, AuthState::Ready);
            assert_eq!(local_metric_count(&counts, "send_intent", "allowed"), 1);

            // Attention::Blocked outranks OwnerCommand (屏蔽 > /bot).
            store
                .write(|w| {
                    space_prefs::set(w, WS, &own_space, Preference::Attention("blocked"), now + 5)
                })
                .unwrap();
            let blocked_err = enforce_write_gate_detailed(
                WriteGatePath::SendIntent,
                store,
                &own_bound,
                &WriteGateCx {
                    ws: WS,
                    connection_id: &h.own_con,
                    hub_space_id: &own_space,
                    now_ms: now + 6,
                    requirement: WriteGateRequirement::OwnerCommand,
                    text: Some("owner /a reply"),
                },
            )
            .unwrap_err();
            assert_eq!(blocked_err.reason, WriteGateReason::SpaceAttentionBlocked);
            assert!(
                blocked_err
                    .user_message()
                    .contains("[hub_write_gate space_attention_blocked]")
            );
            assert_eq!(
                local_metric_count(&counts, "send_intent", "space_attention_blocked"),
                1
            );

            // Restore normal prefs.
            store
                .write(|w| {
                    space_prefs::set(
                        w,
                        WS,
                        &own_space,
                        Preference::Attention("realtime"),
                        now + 7,
                    )?;
                    space_prefs::set_participation_mode(
                        w,
                        &own_space,
                        steve_types::ParticipationMode::Active,
                        true,
                        2,
                        now + 7,
                    )
                })
                .unwrap();

            // 2. WriteBlocked with polluted raw why: user_message suppresses raw "-32006" /
            //    "只读：渠道服务不允许发送" while tracing::warn! logs the cached detail.
            let polluted_why = "只读：渠道服务不允许发送 [ext_ws write_forbidden (-32006)]";
            store
                .write(|w| {
                    steve_channels::write_blocks::record(
                        w,
                        WS,
                        &h.own_con,
                        &own_space,
                        BlockScope::Target,
                        polluted_why,
                        now + 8,
                    )
                })
                .unwrap();
            let wb_err = enforce_write_gate_detailed(
                WriteGatePath::SendIntent,
                store,
                &own_bound,
                &WriteGateCx {
                    ws: WS,
                    connection_id: &h.own_con,
                    hub_space_id: &own_space,
                    now_ms: now + 9,
                    requirement: WriteGateRequirement::MatchingHubMode,
                    text: Some("hello"),
                },
            )
            .unwrap_err();
            assert_eq!(wb_err.reason, WriteGateReason::WriteBlocked);
            let wb_msg = wb_err.user_message();
            assert!(wb_msg.contains("[hub_write_gate write_blocked]"));
            assert!(!wb_msg.contains("只读：渠道服务不允许发送"));
            assert!(!wb_msg.contains("-32006"));
            assert_eq!(
                local_metric_count(&counts, "send_intent", "write_blocked"),
                1
            );
            assert!(
                warn_capture
                    .entries
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(r, d)| r.as_deref() == Some("write_blocked")
                        && d.as_deref().is_some_and(|s| s.contains(polluted_why)))
            );
            store
                .write(|w| steve_channels::write_blocks::lift_connection(w, &h.own_con, true))
                .unwrap();

            // 3. DisclosureBlocked.
            let disc_err = enforce_write_gate_detailed(
                WriteGatePath::SendIntent,
                store,
                &own_bound,
                &WriteGateCx {
                    ws: WS,
                    connection_id: &h.own_con,
                    hub_space_id: &own_space,
                    now_ms: now + 10,
                    requirement: WriteGateRequirement::MatchingHubMode,
                    text: Some("Please check ConfidentialProjectAlpha details"),
                },
            )
            .unwrap_err();
            assert_eq!(disc_err.reason, WriteGateReason::DisclosureBlocked);
            assert!(
                disc_err
                    .user_message()
                    .contains("[hub_write_gate disclosure_blocked]")
            );
            assert_eq!(
                local_metric_count(&counts, "send_intent", "disclosure_blocked"),
                1
            );

            // 4. SpaceInactive.
            store
                .write(|w| {
                    registration::set_state(w, &own_space, registration::State::Archived, now + 11)
                })
                .unwrap();
            let inactive_err = enforce_write_gate_detailed(
                WriteGatePath::SendIntent,
                store,
                &own_bound,
                &WriteGateCx {
                    ws: WS,
                    connection_id: &h.own_con,
                    hub_space_id: &own_space,
                    now_ms: now + 12,
                    requirement: WriteGateRequirement::MatchingHubMode,
                    text: Some("hi"),
                },
            )
            .unwrap_err();
            assert_eq!(inactive_err.reason, WriteGateReason::SpaceInactive);
            assert!(
                inactive_err
                    .user_message()
                    .contains("[hub_write_gate space_inactive]")
            );
            assert_eq!(
                local_metric_count(&counts, "send_intent", "space_inactive"),
                1
            );
            store
                .write(|w| {
                    registration::set_state(w, &own_space, registration::State::Active, now + 13)
                })
                .unwrap();

            // 5. MissingCap.
            store
                .write(|w| {
                    let mut row = steve_store::Connections(w).get(&h.own_con)?.unwrap();
                    row.caps.retain(|c| c != "msg.send_as_user");
                    steve_store::Connections(w).update(&row, now + 14)
                })
                .unwrap();
            let cap_err = enforce_write_gate_detailed(
                WriteGatePath::SendIntent,
                store,
                &own_bound,
                &WriteGateCx {
                    ws: WS,
                    connection_id: &h.own_con,
                    hub_space_id: &own_space,
                    now_ms: now + 15,
                    requirement: WriteGateRequirement::MatchingHubMode,
                    text: Some("hi"),
                },
            )
            .unwrap_err();
            assert_eq!(cap_err.reason, WriteGateReason::MissingCap);
            assert!(
                cap_err
                    .user_message()
                    .contains("[hub_write_gate missing_cap]")
            );
            assert_eq!(local_metric_count(&counts, "send_intent", "missing_cap"), 1);

            // 6. ConfigWritePolicyForbidden.
            store
                .write(|w| {
                    let mut row = steve_store::Connections(w).get(&h.own_con)?.unwrap();
                    row.config["write_policy"] = serde_json::json!("forbidden");
                    steve_store::Connections(w).update(&row, now + 16)
                })
                .unwrap();
            let cfg_err = enforce_write_gate_detailed(
                WriteGatePath::SendIntent,
                store,
                &own_bound,
                &WriteGateCx {
                    ws: WS,
                    connection_id: &h.own_con,
                    hub_space_id: &own_space,
                    now_ms: now + 17,
                    requirement: WriteGateRequirement::MatchingHubMode,
                    text: Some("hi"),
                },
            )
            .unwrap_err();
            assert_eq!(cfg_err.reason, WriteGateReason::ConfigWritePolicyForbidden);
            assert!(
                cfg_err
                    .user_message()
                    .contains("[hub_write_gate config_write_policy_forbidden]")
            );
            assert_eq!(
                local_metric_count(&counts, "send_intent", "config_write_policy_forbidden"),
                1
            );

            // 7. AuthNotReady(AuthState::Degraded) maps to UpstreamUnavailable + Backoff.
            let mut deg_hello = own_bound.effective_hello();
            deg_hello.auth_state = AuthState::Degraded;
            let deg_bound =
                DriverRegistry::new().register("c_deg_only", own_fake.clone(), deg_hello);
            let deg_err = enforce_write_gate_detailed(
                WriteGatePath::SendIntent,
                store,
                &deg_bound,
                &WriteGateCx {
                    ws: WS,
                    connection_id: "c_deg_only",
                    hub_space_id: &own_space,
                    now_ms: now + 18,
                    requirement: WriteGateRequirement::MatchingHubMode,
                    text: Some("hi"),
                },
            )
            .unwrap_err();
            assert_eq!(deg_err.reason, WriteGateReason::AuthNotReady);
            assert_eq!(deg_err.auth_state, Some(AuthState::Degraded));
            assert_eq!(
                deg_err.channel_error.code,
                ChannelErrorCode::UpstreamUnavailable
            );
            assert_eq!(deg_err.channel_error.retry, RetryDirective::Backoff);
            assert!(
                deg_err
                    .user_message()
                    .contains("[hub_write_gate auth_not_ready]")
            );
            assert_eq!(
                local_metric_count(&counts, "send_intent", "auth_not_ready"),
                1
            );
        });
    });

    let reasons: Vec<String> = warn_capture
        .entries
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(r, _)| r.clone())
        .collect();
    for expected in [
        "space_off",
        "space_attention_blocked",
        "write_blocked",
        "disclosure_blocked",
        "space_inactive",
        "missing_cap",
        "config_write_policy_forbidden",
        "auth_not_ready",
    ] {
        assert!(
            reasons.iter().any(|r| r == expected),
            "expected warn log with reason={expected}, got {reasons:?}"
        );
    }
}

#[tokio::test]
async fn auth_state_changed_keeps_write_policy_and_blocks_until_ready() {
    let h = setup_harness();
    let store = h.env.store();
    let now = h.ch.now();

    let (own_space, _) = seed_space_and_msg(store, &h.own_con, "oc_add1_own", "om_add1_own", now);
    let (sib_space, _) = seed_space_and_msg(store, &h.own_con, "oc_add1_sib", "om_add1_sib", now);

    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let hello = fake.hello().await.unwrap();
    let bound = h.ch.drivers().register(&h.own_con, fake, hello);

    store
        .write(|w| {
            let mut row = steve_store::Connections(w).get(&h.own_con)?.unwrap();
            row.config["write_policy"] = serde_json::json!("forbidden");
            steve_store::Connections(w).update(&row, now + 1)?;
            steve_channels::write_blocks::record(
                w,
                WS,
                &h.own_con,
                &own_space,
                BlockScope::Connection,
                "external -32006 readonly",
                now + 1,
            )?;
            steve_channels::write_blocks::record(
                w,
                WS,
                &h.own_con,
                &own_space,
                BlockScope::Target,
                "target -32016 forbidden",
                now + 1,
            )
        })
        .unwrap();

    // Non-Ready AuthStateChanged events must update `bound` in memory immediately while
    // preserving persisted `config["write_policy"] = "forbidden"` and BOTH `write_blocks`.
    for (idx, (auth_state, write_policy)) in [
        (AuthState::Degraded, WritePolicy::Restricted),
        (AuthState::Locked, WritePolicy::Restricted),
        (AuthState::AuthRequired, WritePolicy::Allowed),
    ]
    .into_iter()
    .enumerate()
    {
        let ev_id = format!("ev_add1_non_ready_{idx}");
        inbound_v2::handle_envelope(
            &h.ch,
            WS,
            &bound,
            env_of(
                &ev_id,
                now + 10 + idx as i64,
                InboundEvent::AuthStateChanged(AuthStateEvent {
                    auth_state,
                    write_policy,
                    reason_code: Some("transient".into()),
                }),
            ),
        )
        .await
        .unwrap();
        assert_eq!(bound.effective_hello().auth_state, auth_state);
        assert_eq!(bound.effective_hello().write_policy, write_policy);

        let row = store
            .read(|r| steve_store::Connections(r).get(&h.own_con))
            .unwrap()
            .unwrap();
        assert_eq!(
            row.config.get("write_policy").and_then(|v| v.as_str()),
            Some("forbidden"),
            "non-ready {auth_state:?}/{write_policy:?} must not overwrite write_policy"
        );
        store
            .read(|r| -> steve_store::Result<()> {
                assert!(
                    steve_channels::write_blocks::active(r, &h.own_con, &sib_space, now + 100)?
                        .is_some(),
                    "non-ready {auth_state:?} must keep EVERY_CHAT block on sibling space"
                );
                assert!(
                    steve_channels::write_blocks::active(r, &h.own_con, &own_space, now + 100)?
                        .is_some(),
                    "non-ready {auth_state:?} must keep Target block"
                );
                Ok(())
            })
            .unwrap();
    }

    // Ready + Forbidden persists "forbidden" and keeps BOTH blocks.
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_add1_ready_forbidden",
            now + 20,
            InboundEvent::AuthStateChanged(AuthStateEvent {
                auth_state: AuthState::Ready,
                write_policy: WritePolicy::Forbidden,
                reason_code: Some("confirmed_readonly".into()),
            }),
        ),
    )
    .await
    .unwrap();
    store
        .read(|r| -> steve_store::Result<()> {
            assert!(
                steve_channels::write_blocks::active(r, &h.own_con, &sib_space, now + 100)?
                    .is_some()
            );
            assert!(
                steve_channels::write_blocks::active(r, &h.own_con, &own_space, now + 100)?
                    .is_some()
            );
            Ok(())
        })
        .unwrap();

    // Ready + Restricted updates write_policy="restricted" and lifts EVERY_CHAT only, keeping Target.
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_add1_ready_restricted",
            now + 21,
            InboundEvent::AuthStateChanged(AuthStateEvent {
                auth_state: AuthState::Ready,
                write_policy: WritePolicy::Restricted,
                reason_code: None,
            }),
        ),
    )
    .await
    .unwrap();
    let row = store
        .read(|r| steve_store::Connections(r).get(&h.own_con))
        .unwrap()
        .unwrap();
    assert_eq!(
        row.config.get("write_policy").and_then(|v| v.as_str()),
        Some("restricted")
    );
    store
        .read(|r| -> steve_store::Result<()> {
            assert_eq!(
                steve_channels::write_blocks::active(r, &h.own_con, &sib_space, now + 100)?,
                None,
                "Ready + Restricted must lift EVERY_CHAT connection block"
            );
            assert!(
                steve_channels::write_blocks::active(r, &h.own_con, &own_space, now + 100)?
                    .is_some(),
                "Ready + Restricted must preserve Target block"
            );
            Ok(())
        })
        .unwrap();

    // Re-record EVERY_CHAT, then Ready + Allowed lifts BOTH EVERY_CHAT and Target blocks.
    store
        .write(|w| {
            steve_channels::write_blocks::record(
                w,
                WS,
                &h.own_con,
                &own_space,
                BlockScope::Connection,
                "external -32006 readonly again",
                now + 22,
            )
        })
        .unwrap();
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_add1_ready_allowed",
            now + 23,
            InboundEvent::AuthStateChanged(AuthStateEvent {
                auth_state: AuthState::Ready,
                write_policy: WritePolicy::Allowed,
                reason_code: None,
            }),
        ),
    )
    .await
    .unwrap();
    let row = store
        .read(|r| steve_store::Connections(r).get(&h.own_con))
        .unwrap()
        .unwrap();
    assert_eq!(
        row.config.get("write_policy").and_then(|v| v.as_str()),
        Some("allowed")
    );
    store
        .read(|r| -> steve_store::Result<()> {
            assert_eq!(
                steve_channels::write_blocks::active(r, &h.own_con, &sib_space, now + 100)?,
                None
            );
            assert_eq!(
                steve_channels::write_blocks::active(r, &h.own_con, &own_space, now + 100)?,
                None
            );
            Ok(())
        })
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_v2_persists_root_id_without_backfilling_thread_key() {
    let h = setup_harness();
    let store = h.env.store();
    let now = chrono::Utc::now().timestamp_millis();

    let (space_id, root_msg_id) = seed_space_and_msg(
        store,
        &h.own_con,
        DEFAULT_GROUP_SPACE,
        "om_v2_root_origin",
        now,
    );

    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let v2_bound =
        v2_session::register_v2_driver(&h.ch, WS, &h.own_con, fake, Duration::from_secs(5))
            .await
            .expect("register v2 driver");

    let remote_space = RemoteSpaceId::new(DEFAULT_GROUP_SPACE);
    let outcome = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &v2_bound,
        env_of(
            "ev_v2_root_reply_1",
            now + 10,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    remote_space.clone(),
                    PlatformMessageId::new("om_v2_reply_child"),
                ),
                thread_id: None,
                root_locator: Some(MessageLocator::from_platform(
                    remote_space.clone(),
                    PlatformMessageId::new("om_v2_root_origin"),
                )),
                reply_to: Some(MessageLocator::from_platform(
                    remote_space,
                    PlatformMessageId::new("om_v2_root_origin"),
                )),
                sender: PrincipalRef::human(DEFAULT_PEER_ID, "Ada"),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("plain quote reply without native thread"),
                created_at: TimestampMs::new(now + 10),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: vec![],
                deleted: None,
            }),
        ),
    )
    .await
    .expect("ingest v2 quoted reply");

    let InboundV2Outcome::StoredMessage { message_id, .. } = outcome else {
        panic!("expected StoredMessage, got {outcome:?}");
    };
    assert_ne!(message_id, root_msg_id);

    let (persisted_root, src, by_root) = store
        .read(|r| {
            let root = ingress::root_id_of(r, &space_id, &message_id)?;
            let src = ingress::source(r, WS, &message_id)?;
            let ids = ingress::list_ids_by_root(r, &space_id, "om_v2_root_origin", 10)?;
            Ok::<_, StoreError>((root, src, ids))
        })
        .expect("read persisted root_id via store contract");

    assert_eq!(persisted_root.as_deref(), Some("om_v2_root_origin"));
    assert_eq!(
        src.and_then(|s| s.thread),
        None,
        "quote reply without native thread_id must keep thread_key = NULL"
    );
    assert_eq!(by_root, vec![message_id]);
}
