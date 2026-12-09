//! Integration tests for Step 6 Group A (`channel.v2` P-stack-independent runtime wiring):
//! - A1 (`v2_session`): `hello` handshake, `AccountModeConflict` fail-closed lock, durable cursor
//!   persistence in `chan_cursors` before `ack`, resume across restart, bounded `StreamGap`
//!   backfill, and `CapabilitiesChanged` persistence.
//! - A2 (`inbound_v2`): exhaustive dispatch across all 16 `InboundEvent` variants, `SelfViaPlugin`
//!   echo immunity, `SelfManual` owner takeover cancelling live turns, `SystemNotice` isolation,
//!   proxy-only avatar sync, and fail-closed `InteractionTriggered` + `Thread::stop_space` wiring.
//! - A3 (`turn_router_v2` + `stop_conversation`): space-scoped `WorkLiveEvent` forwarding into
//!   `LiveTurnBridge` (isolated from main web chat) and `stop_conversation` cancelling both
//!   `Thread::stop_space` and open Bot live turns.
//! - A4 (`messages::get` / `page`): `content_v2`, `kind`, `edited_at`, `deleted_at` projection.

#[path = "support/digest_env.rs"]
mod digest_env;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use digest_env::TestEnv;
use steve_channel_api::{
    ACTION_TURN_STOP, ActionId, ActivityStatus, ActorOrigin, AssetId, AuthState, AuthStateEvent,
    CapabilityGapReason, CapabilityState, ChannelDriver, CommandEvent, ContentBlock, DeleteReason,
    EmojiRef, EventId, ExternalBoundary, GapScope, IdempotencyKey, InboundEnvelope, InboundEvent,
    InlineNode, InteractionAck, InteractionEvent, InteractionId, MemberRole, MembershipChangeKind,
    MembershipEvent, MessageContent, MessageCreatedEvent, MessageDeletedEvent, MessageEditedEvent,
    MessageLocator, NoticeCode, PinChangedEvent, PlatformMessageId, PrincipalId, PrincipalRef,
    ReactionChangedEvent, ReactionOp, ReadUpdatedEvent, RemoteSpaceId, SpaceChangeKind,
    SpaceKind as V2SpaceKind, SpaceMember, SpaceMetadata, SpaceUpdatedEvent, StreamGapEvent,
    StreamGapReason, SystemNoticeEvent, SystemNoticeKind, TextStyleFlags, ThreadId,
    ThreadUpdatedEvent, TimestampMs, ToolCategory, TurnEvent, TurnId, TurnTerminalStatus,
    TypingEvent, WritePolicy,
};
use steve_channels::conversations::{SayReceipt, Thread, Turn};
use steve_channels::fake::channel::FakeChannel;
use steve_channels::fake::v2::{
    CapabilityProfile, DEFAULT_DIRECT_SPACE, DEFAULT_GROUP_SPACE, DEFAULT_OWNER_ID,
    FakeChannelDriver,
};
use steve_channels::inbound_v2::{self, InboundV2Outcome};
use steve_channels::live_turn::{
    BotPlacementPolicy, CloseBotTurnParams, HandledInteraction, OpenBotTurnParams,
};
use steve_channels::turn_router_v2;
use steve_channels::v2_session::{self, V2_CURSOR_CONTAINER, V2SessionConfig, V2SessionError};
use steve_channels::{Channels, messages};
use steve_flow::testkit::FakeCore;
use steve_flow::{FlowSetup, LinearExecutor};
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::testkit::{ME, WS, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_store::channel_positions;
use steve_store::channel_spaces::v2 as space_v2;
use steve_store::connections::v2 as conn_v2;
use steve_types::{MessageId, WorkLiveEvent, WorkspaceId};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct RecordingThread {
    stopped_spaces: Mutex<Vec<String>>,
    turns: Mutex<Vec<Turn>>,
}

impl RecordingThread {
    fn stopped(&self) -> Vec<String> {
        self.stopped_spaces.lock().unwrap().clone()
    }

    fn turns(&self) -> Vec<Turn> {
        self.turns.lock().unwrap().clone()
    }
}

impl Thread for RecordingThread {
    fn say(&self, _ws: &str, turn: Turn) -> Result<SayReceipt, String> {
        self.turns.lock().unwrap().push(turn);
        Ok(SayReceipt::accepted("m_fake_turn"))
    }

    fn stop_space(&self, _ws: &str, space: &str) -> Result<bool, String> {
        self.stopped_spaces.lock().unwrap().push(space.to_owned());
        Ok(true)
    }
}

struct Harness {
    env: TestEnv,
    _keys: TempDir,
    ch: Channels,
    thread: Arc<RecordingThread>,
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
        thread,
        con,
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

fn rich_content(text: &str) -> MessageContent {
    MessageContent {
        blocks: vec![
            ContentBlock::Heading {
                level: 2,
                inlines: vec![InlineNode::text("Release Status")],
            },
            ContentBlock::Paragraph {
                inlines: vec![InlineNode::styled(
                    TextStyleFlags::NONE.bold(),
                    vec![InlineNode::text(text)],
                )],
            },
        ],
        plain_fallback: format!("Release Status\n{text}"),
        provenance: Default::default(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn v2_session_persists_cursor_resumes_backfills_gap_and_locks_account_mode() {
    let h = setup();
    let driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));

    let cfg = V2SessionConfig {
        reconnect_base: Duration::from_millis(20),
        reconnect_max: Duration::from_millis(80),
        call_timeout: Duration::from_secs(5),
        gap_page_limit: 50,
        gap_max_pages: 3,
        gap_max_spaces: 10,
        ..V2SessionConfig::default()
    };

    let cancel = CancellationToken::new();
    let task = tokio::spawn(v2_session::run_v2_session(
        h.ch.clone(),
        WS.to_owned(),
        h.con.clone(),
        driver.clone(),
        cfg,
        cancel.clone(),
    ));

    // Wait until driver registers AND opens its subscription stream.
    for _ in 0..100 {
        if h.ch.drivers().get(&h.con).is_some() && driver.subscriber_count() > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(h.ch.drivers().get(&h.con).is_some());
    assert!(driver.subscriber_count() > 0);

    // Inject a live rich message through the driver stream.
    let loc1 = driver.inject_message(
        DEFAULT_GROUP_SPACE,
        PrincipalRef::human("u_alice", "Alice"),
        ActorOrigin::Peer,
        rich_content("Build green"),
        None,
        None,
    );

    // Wait until cursor is durably persisted.
    let mut cursor1 = None;
    for _ in 0..100 {
        cursor1 = h
            .env
            .store()
            .read(|r| channel_positions::external_token(r, &h.con, V2_CURSOR_CONTAINER))
            .expect("read cursor");
        if cursor1.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let cursor1 = cursor1.expect("v2_session must persist cursor in chan_cursors");
    assert!(!cursor1.is_empty());

    // Verify message persisted with Layer 1 content_v2.
    let space_id = h
        .env
        .store()
        .read(|r| steve_channels::spaces::find_as(r, WS, &h.con, DEFAULT_GROUP_SPACE, None))
        .expect("find space")
        .expect("space created")
        .id;
    let page = messages::page(h.env.store(), &space_id, ME, None, 20).expect("page");
    assert_eq!(page.len(), 1);
    assert!(
        page[0].content_v2.is_some(),
        "ChanMessage must project stored content_v2"
    );
    assert_eq!(page[0].content_v2.as_ref().unwrap().blocks.len(), 2);

    // Push CapabilitiesChanged and verify DB + BoundDriver update.
    let mut reduced_caps = driver.hello().await.unwrap().capabilities;
    reduced_caps.cards = CapabilityState::unavailable(CapabilityGapReason::PlatformUnsupported);
    driver.update_capabilities(reduced_caps.clone());
    for _ in 0..50 {
        let db_caps = h
            .env
            .store()
            .read(|r| conn_v2::load_state(r, WS, &h.con))
            .expect("load_state")
            .and_then(|s| s.capabilities);
        if db_caps.as_ref() == Some(&reduced_caps) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let persisted = h
        .env
        .store()
        .read(|r| conn_v2::load_state(r, WS, &h.con))
        .expect("load_state")
        .expect("v2 state");
    assert_eq!(persisted.capabilities.as_ref(), Some(&reduced_caps));
    assert_eq!(
        h.ch.drivers().get(&h.con).unwrap().hello().capabilities,
        reduced_caps
    );

    // Stop the first session cleanly and verify driver unregistered.
    cancel.cancel();
    task.await.expect("join").expect("clean exit");
    assert!(h.ch.drivers().get(&h.con).is_none());

    // AccountModeConflict fail-closed check: DelegatedUser driver MUST be rejected on Bot-locked connection.
    let wrong_mode_driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let err = v2_session::register_v2_driver(
        &h.ch,
        WS,
        &h.con,
        wrong_mode_driver,
        Duration::from_secs(5),
    )
    .await
    .err()
    .expect("must reject account mode flip");
    assert!(
        matches!(err, V2SessionError::AccountModeConflict { .. }),
        "expected AccountModeConflict, got {err:?}"
    );

    // Restart session: resumes from persisted cursor, then handles StreamGap bounded backfill.
    let cancel2 = CancellationToken::new();
    let task2 = tokio::spawn(v2_session::run_v2_session(
        h.ch.clone(),
        WS.to_owned(),
        h.con.clone(),
        driver.clone(),
        cfg,
        cancel2.clone(),
    ));
    for _ in 0..100 {
        if h.ch.drivers().get(&h.con).is_some() && driver.subscriber_count() > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Seed an earlier message into FakeChannelDriver storage and emit StreamGap.
    let _loc2 = driver.inject_message(
        DEFAULT_GROUP_SPACE,
        PrincipalRef::human("u_bob", "Bob"),
        ActorOrigin::Peer,
        MessageContent::plain("Missed during gap"),
        None,
        Some(loc1),
    );
    let now = h.ch.now();
    driver.inject_stream_gap(
        StreamGapReason::UpstreamReconnect,
        GapScope::List {
            spaces: vec![RemoteSpaceId::new(DEFAULT_GROUP_SPACE)],
        },
        TimestampMs::new(0),
        TimestampMs::new(now + 60_000),
    );

    for _ in 0..100 {
        let msgs = messages::page(h.env.store(), &space_id, ME, None, 20).expect("page");
        if msgs.len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let final_msgs = messages::page(h.env.store(), &space_id, ME, None, 20).expect("page");
    assert_eq!(
        final_msgs.len(),
        2,
        "resumed session + gap backfill must deliver both messages"
    );

    cancel2.cancel();
    task2.await.expect("join").expect("clean exit");
}

#[tokio::test(flavor = "multi_thread")]
async fn inbound_v2_handles_all_16_event_variants_echo_immunity_and_owner_takeover() {
    let h = setup();
    let driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let bound =
        v2_session::register_v2_driver(&h.ch, WS, &h.con, driver.clone(), Duration::from_secs(5))
            .await
            .expect("register");
    let now = h.ch.now();
    let remote_space = RemoteSpaceId::new(DEFAULT_GROUP_SPACE);

    // 1. SpaceUpdated (with avatar_asset_id + external avatar_url -> strictly proxy-only!)
    let out = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_space_1",
            now,
            InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: remote_space.clone(),
                change: SpaceChangeKind::Joined,
                metadata: Some(SpaceMetadata {
                    space_id: remote_space.clone(),
                    kind: V2SpaceKind::Group,
                    name: "Core Team".to_owned(),
                    topic: None,
                    avatar_url: Some("https://evil.example/tracker.png".to_owned()),
                    avatar_asset_id: Some(AssetId::new("a.c.oc_v2_all_16.v1")),
                    member_count: Some(3),
                    human_member_count: Some(2),
                    bot_member_count: Some(1),
                    external_boundary: ExternalBoundary::InternalOnly,
                    shared_space_key: None,
                    archived: false,
                    native_url: Some("https://im.example/chat/oc_v2_all_16".to_owned()),
                }),
            }),
        ),
    )
    .await
    .expect("space updated");
    let InboundV2Outcome::SpaceSynced { space_id } = out else {
        panic!("expected SpaceSynced, got {out:?}");
    };
    let meta = h
        .env
        .store()
        .read(|r| space_v2::get_meta(r, &space_id))
        .expect("get_meta")
        .expect("meta present");
    assert_eq!(meta.avatar_asset_id.as_deref(), Some("a.c.oc_v2_all_16.v1"));

    // 2. MessageCreated (Peer, rich Layer-1 blocks)
    let msg_loc =
        MessageLocator::from_platform(remote_space.clone(), PlatformMessageId::new("om_1"));
    let out = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_msg_1",
            now + 1,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: msg_loc.clone(),
                thread_id: Some(ThreadId::new("th_1")),
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("u_alice", "Alice"),
                actor_origin: ActorOrigin::Peer,
                content: rich_content("Original text"),
                created_at: TimestampMs::new(now + 1),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: Vec::new(),
                deleted: None,
            }),
        ),
    )
    .await
    .expect("message created");
    let InboundV2Outcome::StoredMessage {
        message_id: msg_id,
        duplicate: false,
        ..
    } = out
    else {
        panic!("expected StoredMessage, got {out:?}");
    };

    // 2b. MessageCreated with SelfViaPlugin -> echo immunity (never stored as new peer message)
    let echo_out = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_msg_echo",
            now + 2,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    remote_space.clone(),
                    PlatformMessageId::new("om_echo_1"),
                ),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: driver.self_principal(),
                actor_origin: ActorOrigin::SelfViaPlugin {
                    idempotency_key: Some(IdempotencyKey::new("idem_1")),
                },
                content: MessageContent::plain("Bot own echo"),
                created_at: TimestampMs::new(now + 2),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: Vec::new(),
                deleted: None,
            }),
        ),
    )
    .await
    .expect("echo handled");
    assert!(matches!(echo_out, InboundV2Outcome::Ignored(_)));

    // 3. MessageEdited
    let edit_out = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_edit_1",
            now + 3,
            InboundEvent::MessageEdited(MessageEditedEvent {
                target: msg_loc.clone(),
                edited_at: TimestampMs::new(now + 3),
                revision: Some(2),
                editor: Some(PrincipalRef::human("u_alice", "Alice")),
                actor_origin: ActorOrigin::Peer,
                new_content: rich_content("Edited text"),
            }),
        ),
    )
    .await
    .expect("edited");
    assert!(matches!(edit_out, InboundV2Outcome::Edited { .. }));
    let projected = messages::get(h.env.store(), &msg_id)
        .expect("get")
        .expect("msg exists");
    assert_eq!(projected.edited_at, Some(now + 3));
    assert!(
        projected
            .text
            .as_deref()
            .unwrap_or("")
            .contains("Edited text")
    );

    // 4. ReactionChanged (structured EmojiRef)
    let rx_out = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_rx_1",
            now + 4,
            InboundEvent::ReactionChanged(ReactionChangedEvent {
                target: msg_loc.clone(),
                actor: PrincipalRef::human("u_bob", "Bob"),
                actor_origin: ActorOrigin::Peer,
                emoji: EmojiRef::unicode("👍"),
                op: ReactionOp::Add,
                reaction_id: None,
            }),
        ),
    )
    .await
    .expect("reaction");
    assert!(matches!(
        rx_out,
        InboundV2Outcome::ReactionRecorded { matched: true, .. }
    ));

    // 5. MessageDeleted
    let del_out = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_del_1",
            now + 5,
            InboundEvent::MessageDeleted(MessageDeletedEvent {
                target: msg_loc.clone(),
                deleted_at: TimestampMs::new(now + 5),
                actor: Some(PrincipalRef::human("u_alice", "Alice")),
                actor_origin: ActorOrigin::Peer,
                reason: DeleteReason::RecalledBySender,
            }),
        ),
    )
    .await
    .expect("deleted");
    assert!(matches!(del_out, InboundV2Outcome::Deleted { .. }));
    let after_del = messages::get(h.env.store(), &msg_id)
        .expect("get")
        .expect("msg exists");
    assert_eq!(after_del.status, "recalled");
    assert_eq!(after_del.deleted_at, Some(now + 5));

    // 6. SystemNotice (never triggers automation; persists with kind = "system_notice")
    let sys_out = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_sys_1",
            now + 6,
            InboundEvent::SystemNotice(SystemNoticeEvent {
                space_id: remote_space.clone(),
                thread_id: None,
                notice_kind: SystemNoticeKind::SpaceRenamed,
                content: MessageContent::plain("Alice renamed the group"),
                actor: Some(PrincipalRef::human("u_alice", "Alice")),
            }),
        ),
    )
    .await
    .expect("system notice");
    let InboundV2Outcome::SystemNotice {
        message_id: sys_id, ..
    } = sys_out
    else {
        panic!("expected SystemNotice, got {sys_out:?}");
    };
    let sys_msg = messages::get(h.env.store(), &sys_id)
        .expect("get")
        .expect("sys exists");
    assert_eq!(sys_msg.kind.as_deref(), Some("system_notice"));

    // 7. MembershipChanged
    let mem_out = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_mem_1",
            now + 7,
            InboundEvent::MembershipChanged(MembershipEvent {
                space_id: remote_space.clone(),
                change: MembershipChangeKind::Added,
                members: vec![SpaceMember {
                    principal: PrincipalRef::human("u_carol", "Carol"),
                    role: MemberRole::Member,
                    joined_at: Some(TimestampMs::new(now + 7)),
                }],
                external_boundary: Some(ExternalBoundary::HasExternal),
                member_count: Some(4),
            }),
        ),
    )
    .await
    .expect("membership");
    assert!(matches!(
        mem_out,
        InboundV2Outcome::MembershipUpdated { .. }
    ));

    // 8-11. ReadUpdated, PinChanged, ThreadUpdated, Typing
    assert!(matches!(
        inbound_v2::handle_envelope(
            &h.ch,
            WS,
            &bound,
            env_of(
                "ev_read",
                now + 8,
                InboundEvent::ReadUpdated(ReadUpdatedEvent {
                    space_id: remote_space.clone(),
                    thread_id: None,
                    actor: PrincipalRef::human("u_alice", "Alice"),
                    actor_origin: ActorOrigin::Peer,
                    up_to_locator: Some(msg_loc.clone()),
                    up_to_at: Some(TimestampMs::new(now + 8)),
                    unread_count: Some(0),
                }),
            ),
        )
        .await
        .unwrap(),
        InboundV2Outcome::Ignored("read_updated")
    ));
    assert!(matches!(
        inbound_v2::handle_envelope(
            &h.ch,
            WS,
            &bound,
            env_of(
                "ev_pin",
                now + 9,
                InboundEvent::PinChanged(PinChangedEvent {
                    target: msg_loc.clone(),
                    pinned: true,
                    actor: None,
                    actor_origin: ActorOrigin::Peer,
                }),
            ),
        )
        .await
        .unwrap(),
        InboundV2Outcome::Ignored("pin_changed")
    ));
    assert!(matches!(
        inbound_v2::handle_envelope(
            &h.ch,
            WS,
            &bound,
            env_of(
                "ev_thread",
                now + 10,
                InboundEvent::ThreadUpdated(ThreadUpdatedEvent {
                    space_id: remote_space.clone(),
                    thread_id: ThreadId::new("th_1"),
                    title: Some("Topic".to_owned()),
                    archived: Some(false),
                    reply_count: Some(2),
                }),
            ),
        )
        .await
        .unwrap(),
        InboundV2Outcome::Ignored("thread_updated")
    ));
    assert!(matches!(
        inbound_v2::handle_envelope(
            &h.ch,
            WS,
            &bound,
            env_of(
                "ev_typing",
                now + 11,
                InboundEvent::Typing(TypingEvent {
                    space_id: remote_space.clone(),
                    thread_id: None,
                    actor: PrincipalRef::human("u_alice", "Alice"),
                    expires_in_ms: 5000,
                }),
            ),
        )
        .await
        .unwrap(),
        InboundV2Outcome::Ignored("typing")
    ));

    // 12. CommandInvoked -> fast ack
    let cmd_out = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_cmd",
            now + 12,
            InboundEvent::CommandInvoked(CommandEvent {
                interaction_id: InteractionId::new("int_cmd_1"),
                deadline_ms: 3000,
                space_id: remote_space.clone(),
                thread_id: None,
                actor: PrincipalRef::human("u_alice", "Alice"),
                command: "/status".to_owned(),
                raw_args: String::new(),
            }),
        ),
    )
    .await
    .expect("command");
    assert_eq!(cmd_out, InboundV2Outcome::CommandAcked);
    assert!(driver.interaction_acks().iter().any(|(id, ack)| {
        id.as_str() == "int_cmd_1"
            && matches!(
                ack,
                InteractionAck::Toast {
                    code: NoticeCode::ActionAccepted,
                    ..
                }
            )
    }));

    // 13. InteractionTriggered: unknown action -> fail-closed ActionExpired toast;
    //     active live-turn Stop -> cancels live turn AND stops conversation space!
    let unknown_out = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_int_unknown",
            now + 13,
            InboundEvent::InteractionTriggered(InteractionEvent {
                interaction_id: InteractionId::new("int_unknown_1"),
                deadline_ms: 3000,
                space_id: remote_space.clone(),
                thread_id: None,
                target: msg_loc.clone(),
                actor: PrincipalRef::human("u_alice", "Alice"),
                action_id: ActionId::new("custom.stale.button"),
                values: BTreeMap::new(),
            }),
        ),
    )
    .await
    .expect("unknown interaction");
    assert_eq!(
        unknown_out,
        InboundV2Outcome::InteractionHandled(HandledInteraction::NotLiveTurnAction)
    );
    assert!(driver.interaction_acks().iter().any(|(id, ack)| {
        id.as_str() == "int_unknown_1"
            && matches!(
                ack,
                InteractionAck::Toast {
                    code: NoticeCode::ActionExpired,
                    ..
                }
            )
    }));

    let turn_id = TurnId::new("turn_stop_test_1");
    // R2-B2: Newly joined muted/non-private group space MUST refuse Bot live-turn streaming.
    let refused =
        h.ch.live_turns()
            .open_bot_turn(
                &bound,
                Some(h.env.store()),
                OpenBotTurnParams {
                    turn_id: TurnId::new("turn_refused_muted_group"),
                    idempotency_key: IdempotencyKey::new("open_refused_1"),
                    workspace_id: WS.to_owned(),
                    connection_id: h.con.clone(),
                    hub_space_id: space_id.clone(),
                    remote_space_id: remote_space.clone(),
                    space_kind: V2SpaceKind::Group,
                    existing_thread_id: None,
                    trigger_locator: None,
                    trigger_message_id: Some(msg_id.clone()),
                    sender_account_id: None,
                    requester: PrincipalRef::human("u_alice", "Alice"),
                    owner_principal_ids: vec![PrincipalId::new("u_owner")],
                    task_id: None,
                    placement: BotPlacementPolicy::default(),
                    can_stop: true,
                    locale: Some("zh-CN".to_owned()),
                },
                now + 13,
            )
            .await
            .expect_err("non-private muted group space must refuse open_bot_turn");
    assert_eq!(
        refused.code,
        steve_channel_api::ChannelErrorCode::WriteForbidden
    );

    // Seed an unmuted, verified owner-only private DM space for Bot live-turn stop & takeover tests.
    let remote_dm_space = RemoteSpaceId::new(DEFAULT_DIRECT_SPACE);
    let dm_space_id =
        seed_verified_private_dm(h.env.store(), &h.con, DEFAULT_DIRECT_SPACE, now + 13);

    let turn_handle =
        h.ch.live_turns()
            .open_bot_turn(
                &bound,
                Some(h.env.store()),
                OpenBotTurnParams {
                    turn_id: turn_id.clone(),
                    idempotency_key: IdempotencyKey::new("open_stop_1"),
                    workspace_id: WS.to_owned(),
                    connection_id: h.con.clone(),
                    hub_space_id: dm_space_id.clone(),
                    remote_space_id: remote_dm_space.clone(),
                    space_kind: V2SpaceKind::Direct,
                    existing_thread_id: None,
                    trigger_locator: None,
                    trigger_message_id: Some(msg_id.clone()),
                    sender_account_id: None,
                    requester: PrincipalRef::human("u_alice", "Alice"),
                    owner_principal_ids: vec![PrincipalId::new("u_owner")],
                    task_id: None,
                    placement: BotPlacementPolicy::default(),
                    can_stop: true,
                    locale: Some("zh-CN".to_owned()),
                },
                now + 14,
            )
            .await
            .expect("open turn");
    let stop_card_loc = turn_handle.locator.expect("card locator");
    let stop_cancel =
        h.ch.live_turns()
            .cancel_token(&turn_id)
            .expect("active cancel token before TurnStop");
    let mut stop_vals = BTreeMap::new();
    stop_vals.insert("turn_id".to_owned(), turn_id.as_str().to_owned());
    let stop_out = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_int_stop",
            now + 15,
            InboundEvent::InteractionTriggered(InteractionEvent {
                interaction_id: InteractionId::new("int_stop_1"),
                deadline_ms: 3000,
                space_id: remote_dm_space.clone(),
                thread_id: None,
                target: stop_card_loc,
                actor: PrincipalRef::human("u_alice", "Alice"),
                action_id: ActionId::new(ACTION_TURN_STOP),
                values: stop_vals,
            }),
        ),
    )
    .await
    .expect("stop interaction");
    assert!(matches!(
        stop_out,
        InboundV2Outcome::InteractionHandled(HandledInteraction::TurnStopped { .. })
    ));
    assert!(
        stop_cancel.is_cancelled(),
        "live turn cancel_token must be cancelled"
    );
    assert_eq!(
        driver.live_turn(&turn_id).and_then(|t| t.terminal_status),
        Some(TurnTerminalStatus::Cancelled),
        "TurnStop must close the active live turn card as Cancelled"
    );
    assert_eq!(
        h.thread.stopped(),
        vec![format!("chan:{dm_space_id}")],
        "TurnStopped must propagate to Thread::stop_space"
    );

    // Owner takeover via SelfManual cancels & closes active live turn!
    let turn_takeover = TurnId::new("turn_takeover_1");
    h.ch.live_turns()
        .open_bot_turn(
            &bound,
            Some(h.env.store()),
            OpenBotTurnParams {
                turn_id: turn_takeover.clone(),
                idempotency_key: IdempotencyKey::new("open_takeover_1"),
                workspace_id: WS.to_owned(),
                connection_id: h.con.clone(),
                hub_space_id: dm_space_id.clone(),
                remote_space_id: remote_dm_space.clone(),
                space_kind: V2SpaceKind::Direct,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: None,
                sender_account_id: None,
                requester: PrincipalRef::human("u_alice", "Alice"),
                owner_principal_ids: vec![PrincipalId::new("u_owner")],
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: None,
            },
            now + 16,
        )
        .await
        .expect("open takeover turn");
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_self_manual",
            now + 17,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    remote_dm_space.clone(),
                    PlatformMessageId::new("om_owner_manual"),
                ),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("u_owner", "Owner"),
                actor_origin: ActorOrigin::SelfManual,
                content: MessageContent::plain("I will reply manually"),
                created_at: TimestampMs::new(now + 17),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: Vec::new(),
                deleted: None,
            }),
        ),
    )
    .await
    .expect("self manual");
    assert_eq!(
        driver
            .live_turn(&turn_takeover)
            .and_then(|t| t.terminal_status),
        Some(TurnTerminalStatus::Cancelled),
        "SelfManual owner message must cancel & terminalize open Bot live turn"
    );

    // 14-16. StreamGap, AuthStateChanged, CapabilitiesChanged
    assert!(matches!(
        inbound_v2::handle_envelope(
            &h.ch,
            WS,
            &bound,
            env_of(
                "ev_gap",
                now + 18,
                InboundEvent::StreamGap(StreamGapEvent {
                    reason: StreamGapReason::BufferOverflow,
                    affected_spaces: GapScope::All,
                    from_ms: TimestampMs::new(now),
                    to_ms: TimestampMs::new(now + 18),
                }),
            ),
        )
        .await
        .unwrap(),
        InboundV2Outcome::StreamGapRequested(_)
    ));
    assert_eq!(
        inbound_v2::handle_envelope(
            &h.ch,
            WS,
            &bound,
            env_of(
                "ev_auth",
                now + 19,
                InboundEvent::AuthStateChanged(AuthStateEvent {
                    auth_state: AuthState::Degraded,
                    write_policy: WritePolicy::Forbidden,
                    reason_code: Some("rate_limited".to_owned()),
                }),
            ),
        )
        .await
        .unwrap(),
        InboundV2Outcome::AuthStateUpdated(AuthState::Degraded)
    );
    assert_eq!(bound.hello().auth_state, AuthState::Degraded);
    assert_eq!(
        inbound_v2::handle_envelope(
            &h.ch,
            WS,
            &bound,
            env_of(
                "ev_caps",
                now + 20,
                InboundEvent::CapabilitiesChanged(bound.hello().capabilities),
            ),
        )
        .await
        .unwrap(),
        InboundV2Outcome::CapabilitiesUpdated
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn turn_router_v2_routes_space_live_events_and_stop_conversation_cancels_both() {
    let h = setup();
    let driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let bound =
        v2_session::register_v2_driver(&h.ch, WS, &h.con, driver.clone(), Duration::from_secs(5))
            .await
            .expect("register");
    let now = h.ch.now();
    let remote_space = RemoteSpaceId::new(DEFAULT_GROUP_SPACE);

    let InboundV2Outcome::SpaceSynced { space_id } = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_router_space",
            now,
            InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: remote_space.clone(),
                change: SpaceChangeKind::Joined,
                metadata: Some(SpaceMetadata {
                    space_id: remote_space.clone(),
                    kind: V2SpaceKind::Group,
                    name: "Router Space".to_owned(),
                    topic: None,
                    avatar_url: None,
                    avatar_asset_id: None,
                    member_count: Some(2),
                    human_member_count: Some(1),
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
    .expect("space") else {
        panic!("expected SpaceSynced");
    };

    let turn_id = TurnId::new("turn_router_1");
    let group_refused =
        h.ch.live_turns()
            .open_bot_turn(
                &bound,
                Some(h.env.store()),
                OpenBotTurnParams {
                    turn_id: TurnId::new("turn_router_group_refused"),
                    idempotency_key: IdempotencyKey::new("open_router_refused"),
                    workspace_id: WS.to_owned(),
                    connection_id: h.con.clone(),
                    hub_space_id: space_id.clone(),
                    remote_space_id: remote_space.clone(),
                    space_kind: V2SpaceKind::Group,
                    existing_thread_id: None,
                    trigger_locator: None,
                    trigger_message_id: None,
                    sender_account_id: None,
                    requester: PrincipalRef::human("u_alice", "Alice"),
                    owner_principal_ids: Vec::new(),
                    task_id: None,
                    placement: BotPlacementPolicy::default(),
                    can_stop: true,
                    locale: None,
                },
                now + 1,
            )
            .await
            .expect_err("muted/non-private group must refuse live turn");
    assert_eq!(
        group_refused.code,
        steve_channel_api::ChannelErrorCode::WriteForbidden
    );

    let dm_remote = RemoteSpaceId::new(DEFAULT_DIRECT_SPACE);
    let dm_space_id =
        seed_verified_private_dm(h.env.store(), &h.con, DEFAULT_DIRECT_SPACE, now + 1);
    h.ch.live_turns()
        .open_bot_turn(
            &bound,
            Some(h.env.store()),
            OpenBotTurnParams {
                turn_id: turn_id.clone(),
                idempotency_key: IdempotencyKey::new("open_router_1"),
                workspace_id: WS.to_owned(),
                connection_id: h.con.clone(),
                hub_space_id: dm_space_id.clone(),
                remote_space_id: dm_remote,
                space_kind: V2SpaceKind::Direct,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: None,
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: None,
            },
            now + 2,
        )
        .await
        .expect("open turn");

    // 1. Main web chat event (`space: None`) MUST NOT route to channel live turn.
    let main_ev = WorkLiveEvent::SteveDraft {
        ws: WorkspaceId::from(WS.to_owned()),
        space: None,
        mid: MessageId::from("m_main".to_owned()),
        thought: "Main thought".to_owned(),
        text: "Main answer".to_owned(),
    };
    assert_eq!(
        turn_router_v2::route_work_live_event(&h.ch, &main_ev).await,
        0
    );

    // 2. Space-scoped channel event (`space: Some("chan:<space_id>")`) routes cleanly!
    let chan_space = format!("chan:{dm_space_id}");
    let draft_ev = WorkLiveEvent::SteveDraft {
        ws: WorkspaceId::from(WS.to_owned()),
        space: Some(chan_space.clone()),
        mid: MessageId::from("m_chan".to_owned()),
        thought: "Checking logs".to_owned(),
        text: "Partial answer".to_owned(),
    };
    let forwarded = turn_router_v2::route_work_live_event(&h.ch, &draft_ev).await;
    assert!(
        forwarded >= 1,
        "space-scoped draft event must forward to active live turn"
    );
    let stored = driver.live_turn(&turn_id).expect("live turn exists");
    assert!(
        !stored.events.is_empty(),
        "driver must receive pushed TurnEvents"
    );

    // 3. stop_conversation cancels BOTH steve-core guest thread AND active Bot live turn!
    let viewer = h.ch.modules().viewer(&caller(WS, ME)).expect("viewer");
    let outcome =
        h.ch.stop_conversation(WS, &viewer, &chan_space)
            .await
            .expect("stop_conversation");
    assert!(outcome.stopped);
    assert_eq!(outcome.turns_cancelled, 1);
    assert_eq!(h.thread.stopped(), vec![chan_space]);
    assert_eq!(
        driver.live_turn(&turn_id).and_then(|t| t.terminal_status),
        Some(TurnTerminalStatus::Cancelled)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn v2_turn_router_forwards_steve_thinking_phases_and_keeps_delegated_turns_silent() {
    let h = setup();
    let driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let bound =
        v2_session::register_v2_driver(&h.ch, WS, &h.con, driver.clone(), Duration::from_secs(5))
            .await
            .expect("register");
    let now = h.ch.now();

    let dm_remote = RemoteSpaceId::new(DEFAULT_DIRECT_SPACE);
    let dm_space_id =
        seed_verified_private_dm(h.env.store(), &h.con, DEFAULT_DIRECT_SPACE, now + 1);
    let turn_id = TurnId::new("turn_thinking_phase_1");
    h.ch.live_turns()
        .open_bot_turn(
            &bound,
            Some(h.env.store()),
            OpenBotTurnParams {
                turn_id: turn_id.clone(),
                idempotency_key: IdempotencyKey::new("open_thinking_1"),
                workspace_id: WS.to_owned(),
                connection_id: h.con.clone(),
                hub_space_id: dm_space_id.clone(),
                remote_space_id: dm_remote,
                space_kind: V2SpaceKind::Direct,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: None,
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: Some("zh-CN".to_owned()),
            },
            now + 2,
        )
        .await
        .expect("open turn");

    let chan_space = format!("chan:{dm_space_id}");
    h.ch.live_turns().register_origin(&turn_id, "origin_A");

    // 1. Space-scoped SteveThinking route phase opens the "phase" activity on the matching Bot card.
    let route_ev = WorkLiveEvent::SteveThinking {
        on: true,
        ws: WorkspaceId::from(WS.to_owned()),
        space: Some(chan_space.clone()),
        mid: Some(MessageId::from("origin_A".to_owned())),
        phase: Some("route".to_owned()),
        started_at: None,
        at: None,
    };
    let forwarded = turn_router_v2::route_work_live_event(&h.ch, &route_ev).await;
    assert_eq!(
        forwarded, 1,
        "SteveThinking(route) must forward to active Bot live turn"
    );

    // Mismatched `mid` must NOT leak into turn_thinking_phase_1!
    let mismatch_ev = WorkLiveEvent::SteveThinking {
        on: true,
        ws: WorkspaceId::from(WS.to_owned()),
        space: Some(chan_space.clone()),
        mid: Some(MessageId::from("origin_OTHER".to_owned())),
        phase: Some("research".to_owned()),
        started_at: None,
        at: None,
    };
    assert_eq!(
        turn_router_v2::route_work_live_event(&h.ch, &mismatch_ev).await,
        0
    );

    // 2. Subsequent research phase updates the same activity; identical repeat coalesces.
    let research_ev = WorkLiveEvent::SteveThinking {
        on: true,
        ws: WorkspaceId::from(WS.to_owned()),
        space: Some(chan_space.clone()),
        mid: Some(MessageId::from("origin_A".to_owned())),
        phase: Some("research".to_owned()),
        started_at: None,
        at: None,
    };
    assert_eq!(
        turn_router_v2::route_work_live_event(&h.ch, &research_ev).await,
        1
    );
    assert_eq!(
        turn_router_v2::route_work_live_event(&h.ch, &research_ev).await,
        0
    );

    // 3. `on: true, phase: None` produces no redundant update; `on: false` finishes the phase activity.
    let bare_on_ev = WorkLiveEvent::SteveThinking {
        on: true,
        ws: WorkspaceId::from(WS.to_owned()),
        space: Some(chan_space.clone()),
        mid: Some(MessageId::from("origin_A".to_owned())),
        phase: None,
        started_at: None,
        at: None,
    };
    assert_eq!(
        turn_router_v2::route_work_live_event(&h.ch, &bare_on_ev).await,
        0
    );

    let off_ev = WorkLiveEvent::SteveThinking {
        on: false,
        ws: WorkspaceId::from(WS.to_owned()),
        space: Some(chan_space.clone()),
        mid: Some(MessageId::from("origin_A".to_owned())),
        phase: None,
        started_at: None,
        at: None,
    };
    assert_eq!(
        turn_router_v2::route_work_live_event(&h.ch, &off_ev).await,
        1
    );

    let stored = driver.live_turn(&turn_id).expect("live turn exists");
    assert!(stored.events.iter().any(|(_, ev)| matches!(
        ev,
        TurnEvent::ActivityStarted { activity_id, category: ToolCategory::Other, name, detail: Some(detail), .. }
            if activity_id == "phase" && name == "处理进度" && detail == "正在理解消息"
    )), "expected zh-CN route activity started, got {:?}", stored.events);
    assert!(
        stored.events.iter().any(|(_, ev)| matches!(
            ev,
            TurnEvent::ActivityUpdated { activity_id, detail }
                if activity_id == "phase" && detail == "正在查阅资料"
        )),
        "expected zh-CN research activity updated, got {:?}",
        stored.events
    );
    assert!(stored.events.iter().any(|(_, ev)| matches!(
        ev,
        TurnEvent::ActivityFinished { activity_id, status: ActivityStatus::Succeeded, .. }
            if activity_id == "phase"
    )));

    // 3b. English turn locale emits English labels.
    let turn_en = TurnId::new("turn_thinking_phase_en");
    h.ch.live_turns()
        .open_bot_turn(
            &bound,
            Some(h.env.store()),
            OpenBotTurnParams {
                turn_id: turn_en.clone(),
                idempotency_key: IdempotencyKey::new("open_thinking_en"),
                workspace_id: WS.to_owned(),
                connection_id: h.con.clone(),
                hub_space_id: dm_space_id.clone(),
                remote_space_id: RemoteSpaceId::new(DEFAULT_DIRECT_SPACE),
                space_kind: V2SpaceKind::Direct,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: None,
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: Some("en-US".to_owned()),
            },
            now + 3,
        )
        .await
        .expect("open en turn");
    h.ch.live_turns().register_origin(&turn_en, "origin_EN");
    let route_en = WorkLiveEvent::SteveThinking {
        on: true,
        ws: WorkspaceId::from(WS.to_owned()),
        space: Some(chan_space.clone()),
        mid: Some(MessageId::from("origin_EN".to_owned())),
        phase: Some("route".to_owned()),
        started_at: None,
        at: None,
    };
    assert_eq!(
        turn_router_v2::route_work_live_event(&h.ch, &route_en).await,
        1
    );
    let stored_en = driver.live_turn(&turn_en).expect("en live turn exists");
    assert!(
        stored_en.events.iter().any(|(_, ev)| matches!(
            ev,
            TurnEvent::ActivityStarted { activity_id, name, detail: Some(detail), .. }
                if activity_id == "phase" && name == "Status" && detail == "Understanding message"
        )),
        "expected en-US route activity started, got {:?}",
        stored_en.events
    );

    // 4. Main web chat (`space: None`) and spaces with no open Bot live turn (`/a` DelegatedUser) emit 0 events.
    let main_ev = WorkLiveEvent::SteveThinking {
        on: true,
        ws: WorkspaceId::from(WS.to_owned()),
        space: None,
        mid: Some(MessageId::from("origin_MAIN".to_owned())),
        phase: Some("route".to_owned()),
        started_at: None,
        at: None,
    };
    assert_eq!(
        turn_router_v2::route_work_live_event(&h.ch, &main_ev).await,
        0
    );

    let no_turn_ev = WorkLiveEvent::SteveThinking {
        on: true,
        ws: WorkspaceId::from(WS.to_owned()),
        space: Some("chan:spc_delegated_only".to_owned()),
        mid: Some(MessageId::from("origin_DELEGATED".to_owned())),
        phase: Some("route".to_owned()),
        started_at: None,
        at: None,
    };
    assert_eq!(
        turn_router_v2::route_work_live_event(&h.ch, &no_turn_ev).await,
        0
    );
}

fn seed_verified_private_dm(
    store: &steve_store::Store,
    conn_id: &str,
    remote_space: &str,
    now_ms: i64,
) -> String {
    use steve_store::channel_spaces::{members as space_members, registration, rows};
    store
        .write(|w| -> steve_store::Result<String> {
            let me_party = steve_store::Contacts::new(w)
                .me(WS, ME)?
                .expect("owner me party");
            let handle = format!("fake-realm-1:id:{DEFAULT_OWNER_ID}");
            let owner_acc_id =
                match steve_store::Accounts(w).by_handle(WS, FakeChannel::SYSTEM, &handle)? {
                    Some(id) => id,
                    None => {
                        steve_store::Accounts(w)
                            .insert(
                                WS,
                                &steve_store::account_rows::NewAccount {
                                    system_id: FakeChannel::SYSTEM.into(),
                                    family: "im".into(),
                                    party_id: me_party.id.clone(),
                                    kind: "user".into(),
                                    handle,
                                    handle_display: "Owner".into(),
                                    display_name: "Owner".into(),
                                    verified: true,
                                    confidence: 1.0,
                                    source: "test".into(),
                                    source_label: "test".into(),
                                },
                            )?
                            .id
                    }
                };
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
            let sp = rows::by_chat(w, WS, remote_space)?
                .into_iter()
                .find(|s| s.connection_id == conn_id)
                .expect("seeded private DM");
            space_members::add(w, WS, &sp.id, &owner_acc_id, "member", now_ms)?;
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
            Ok(sp.id)
        })
        .expect("seed verified private DM")
}

#[tokio::test(flavor = "multi_thread")]
async fn enterprise_tenant_binds_org_domains_and_bounded_directory_self_context() {
    let h = setup();
    // Grant `directory.read` on the connection per B9 capability gating.
    steve_store::testkit::channels::set_connection_caps(
        h.env.store(),
        &h.con,
        &[
            "msg.receive",
            "msg.send",
            "msg.send_as_user",
            v2_session::DIRECTORY_READ_CAP,
        ],
    )
    .expect("enable directory.read cap");
    let driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let bound =
        v2_session::register_v2_driver(&h.ch, WS, &h.con, driver.clone(), Duration::from_secs(5))
            .await
            .expect("register enterprise driver");

    // 1. Handshake persisted `org_party_id` and verified enterprise domains.
    let conn_state = h
        .env
        .store()
        .read(|r| steve_store::connections::v2::load_state(r, WS, &h.con))
        .unwrap()
        .expect("v2 state");
    assert_eq!(
        conn_state.tenant_kind,
        Some(steve_channel_api::TenantKind::Enterprise)
    );
    assert_eq!(conn_state.tenant_name.as_deref(), Some("Fake Workspace"));
    let org_id = conn_state
        .org_party_id
        .expect("enterprise connection must bind org_party_id");
    let domains = h
        .env
        .store()
        .read(|r| r.contacts().domains(WS, &org_id))
        .unwrap();
    assert!(
        domains.iter().any(|d| d == "example.com"),
        "verified_domains must persist on enterprise org: {domains:?}"
    );

    // 2. Bounded Layer-1 `directory.self_context` sync enriches owner + manager chain + direct reports.
    let synced = v2_session::sync_enterprise_directory_anchor(
        &h.ch,
        WS,
        &h.con,
        &bound,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(driver.directory_self_context_calls(), 1);
    assert!(
        synced >= 2,
        "expected owner + reporting-line contacts enriched, got {synced}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn personal_tenant_never_creates_org_or_calls_directory_self_context() {
    let h = setup();
    let driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    driver.set_tenant(steve_channel_api::TenantInfo::personal(), None);
    let bound =
        v2_session::register_v2_driver(&h.ch, WS, &h.con, driver.clone(), Duration::from_secs(5))
            .await
            .expect("register personal driver");

    let conn_state = h
        .env
        .store()
        .read(|r| steve_store::connections::v2::load_state(r, WS, &h.con))
        .unwrap()
        .expect("v2 state");
    assert_eq!(
        conn_state.tenant_kind,
        Some(steve_channel_api::TenantKind::Personal)
    );
    assert_eq!(conn_state.tenant_name, None);
    assert_eq!(
        conn_state.org_party_id, None,
        "personal account must NEVER bind an org_party_id"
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
    assert_eq!(
        driver.directory_self_context_calls(),
        0,
        "personal account must never invoke directory.self_context"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn channel_v2_audience_converges_with_fail_closed_boundary_bot_count_and_members_complete() {
    use steve_channels::disclosure::{AudienceReason, AudienceScope, evaluate_space_audience};
    use steve_store::channel_spaces::{members, rows};

    let h = setup();
    let driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let bound =
        v2_session::register_v2_driver(&h.ch, WS, &h.con, driver.clone(), Duration::from_secs(5))
            .await
            .expect("register bot driver");
    let now = h.ch.now();

    // Create a group space and a DM space through real `inbound_v2::handle_envelope` so
    // `space_identities` tracks `h.con` as live.
    let InboundV2Outcome::SpaceSynced { space_id: group_id } = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_aud_group",
            now,
            InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::new("oc_v2_aud_group"),
                change: SpaceChangeKind::Joined,
                metadata: Some(SpaceMetadata {
                    space_id: RemoteSpaceId::new("oc_v2_aud_group"),
                    kind: V2SpaceKind::Group,
                    name: "V2 Audience Group".to_owned(),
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
    .expect("group space") else {
        panic!("expected SpaceSynced for group");
    };
    let InboundV2Outcome::SpaceSynced { space_id: dm_id } = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &bound,
        env_of(
            "ev_aud_dm",
            now + 1,
            InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: RemoteSpaceId::new("oc_v2_aud_dm"),
                change: SpaceChangeKind::Joined,
                metadata: Some(SpaceMetadata {
                    space_id: RemoteSpaceId::new("oc_v2_aud_dm"),
                    kind: V2SpaceKind::Direct,
                    name: "V2 DM".to_owned(),
                    topic: None,
                    avatar_url: None,
                    avatar_asset_id: None,
                    member_count: Some(2),
                    human_member_count: Some(1),
                    bot_member_count: Some(1),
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
        panic!("expected SpaceSynced for dm");
    };

    // Seed two workspace human members (owner `ME` + colleague `u_peer_ws`) and record our own bot.
    steve_store::testkit::channels::seed::people::seed_member_user(
        h.env.store(),
        WS,
        "u_peer_ws",
        "Peer",
    )
    .unwrap();
    let bot_account_id = h
        .env
        .store()
        .write(|w| -> steve_store::Result<String> {
            let owner = steve_store::connections::owner(w, WS, &h.con)?.expect("connection owner");
            let owner_party = steve_modules::contacts::service::ensure_base(w, &caller(WS, ME))
                .expect("owner base party");
            let mut peer_new = steve_store::NewParty::new("contact", "Peer", ME);
            peer_new.user_id = Some("u_peer_ws".to_owned());
            let peer_party = w.contacts().insert(WS, &peer_new)?;
            let owner_human = steve_store::Accounts(w).insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: "feishu".into(),
                    family: "feishu_user".into(),
                    party_id: owner_party.id,
                    kind: "personal".into(),
                    handle: "u_owner_human".into(),
                    handle_display: "u_owner_human".into(),
                    display_name: "Owner".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "sync".into(),
                    source_label: String::new(),
                },
            )?;
            let peer_acc = steve_store::Accounts(w).insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: "feishu".into(),
                    family: "feishu_user".into(),
                    party_id: peer_party.id,
                    kind: "personal".into(),
                    handle: "u_peer_human".into(),
                    handle_display: "u_peer_human".into(),
                    display_name: "Peer".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "sync".into(),
                    source_label: String::new(),
                },
            )?;
            members::add(w, WS, &group_id, &owner_human.id, "owner", now)?;
            members::add(w, WS, &group_id, &peer_acc.id, "member", now)?;
            members::add(w, WS, &group_id, &owner.account, "member", now)?;
            members::add(w, WS, &dm_id, &owner_human.id, "member", now)?;
            Ok(owner.account)
        })
        .unwrap();

    // Case 1: Incomplete sync (`members_complete = false`) fails closed and leaves `membership_verified_conn = NULL`.
    h.env
        .store()
        .write(|w| {
            space_v2::update_meta(
                w,
                WS,
                &group_id,
                &space_v2::SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    external_boundary: ExternalBoundary::InternalOnly,
                    members_complete: false,
                    member_count: Some(3),
                    human_member_count: Some(2),
                    bot_member_count: Some(1),
                    verified_conn: Some(&h.con),
                },
                steve_types::SpaceEventKind::Data,
                now + 1,
            )
        })
        .unwrap();
    let eval_incomplete = h
        .env
        .store()
        .read(|r| {
            let sp = rows::get(r, &group_id)?.unwrap();
            assert_eq!(sp.membership_verified_conn, None);
            evaluate_space_audience(r, &sp, &bot_account_id, ME, now + 2)
        })
        .unwrap();
    assert_eq!(eval_incomplete.scope, AudienceScope::SpaceOnly);
    assert_eq!(eval_incomplete.reason, AudienceReason::MembersIncomplete);

    // Case 2: Complete internal-only sync (`human=2, bot=1 <= own_bots=1`) upgrades cleanly to Workspace!
    h.env
        .store()
        .write(|w| {
            space_v2::update_meta(
                w,
                WS,
                &group_id,
                &space_v2::SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    external_boundary: ExternalBoundary::InternalOnly,
                    members_complete: true,
                    member_count: Some(3),
                    human_member_count: Some(2),
                    bot_member_count: Some(1),
                    verified_conn: Some(&h.con),
                },
                steve_types::SpaceEventKind::Data,
                now + 3,
            )
        })
        .unwrap();
    let eval_complete = h
        .env
        .store()
        .read(|r| {
            let sp = rows::get(r, &group_id)?.unwrap();
            assert_eq!(sp.membership_verified_conn.as_deref(), Some(h.con.as_str()));
            evaluate_space_audience(r, &sp, &bot_account_id, ME, now + 4)
        })
        .unwrap();
    assert_eq!(eval_complete.scope, AudienceScope::Workspace);
    assert_eq!(eval_complete.reason, AudienceReason::WorkspaceComplete);

    // Case 3: Silent third-party bot (`bot_member_count = 2 > own_bots = 1`) fails closed as ForeignBotPresent.
    h.env
        .store()
        .write(|w| {
            space_v2::update_meta(
                w,
                WS,
                &group_id,
                &space_v2::SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    external_boundary: ExternalBoundary::InternalOnly,
                    members_complete: true,
                    member_count: Some(4),
                    human_member_count: Some(2),
                    bot_member_count: Some(2),
                    verified_conn: Some(&h.con),
                },
                steve_types::SpaceEventKind::Data,
                now + 5,
            )
        })
        .unwrap();
    let eval_bot = h
        .env
        .store()
        .read(|r| {
            let sp = rows::get(r, &group_id)?.unwrap();
            evaluate_space_audience(r, &sp, &bot_account_id, ME, now + 6)
        })
        .unwrap();
    assert_eq!(eval_bot.scope, AudienceScope::SpaceOnly);
    assert_eq!(eval_bot.reason, AudienceReason::ForeignBotPresent);

    // Case 4: HasExternal fails closed and clears `membership_verified_conn`.
    h.env
        .store()
        .write(|w| {
            space_v2::update_meta(
                w,
                WS,
                &group_id,
                &space_v2::SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    external_boundary: ExternalBoundary::HasExternal,
                    members_complete: true,
                    member_count: Some(3),
                    human_member_count: Some(2),
                    bot_member_count: Some(1),
                    verified_conn: Some(&h.con),
                },
                steve_types::SpaceEventKind::Data,
                now + 7,
            )
        })
        .unwrap();
    let eval_ext = h
        .env
        .store()
        .read(|r| {
            let sp = rows::get(r, &group_id)?.unwrap();
            assert_eq!(sp.membership_verified_conn, None);
            evaluate_space_audience(r, &sp, &bot_account_id, ME, now + 8)
        })
        .unwrap();
    assert_eq!(eval_ext.scope, AudienceScope::SpaceOnly);
    assert_eq!(eval_ext.reason, AudienceReason::HasExternal);

    // Case 5: channel.v2 DM with `ExternalBoundary::Unknown` fails closed (`MembershipUnverified`).
    h.env
        .store()
        .write(|w| {
            space_v2::update_meta(
                w,
                WS,
                &dm_id,
                &space_v2::SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    external_boundary: ExternalBoundary::Unknown,
                    members_complete: true,
                    member_count: Some(2),
                    human_member_count: Some(1),
                    bot_member_count: Some(1),
                    verified_conn: Some(&h.con),
                },
                steve_types::SpaceEventKind::Data,
                now + 9,
            )
        })
        .unwrap();
    let eval_dm_unknown = h
        .env
        .store()
        .read(|r| {
            let sp = rows::get(r, &dm_id)?.unwrap();
            evaluate_space_audience(r, &sp, &bot_account_id, ME, now + 10)
        })
        .unwrap();
    assert_eq!(eval_dm_unknown.scope, AudienceScope::SpaceOnly);
    assert_eq!(eval_dm_unknown.reason, AudienceReason::MembershipUnverified);
}

#[tokio::test(flavor = "multi_thread")]
async fn close_bot_turn_finishes_open_phase_activity_without_thinking_off() {
    let h = setup();
    let driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let bound =
        v2_session::register_v2_driver(&h.ch, WS, &h.con, driver.clone(), Duration::from_secs(5))
            .await
            .expect("register");
    let now = h.ch.now();
    let dm_remote = RemoteSpaceId::new(DEFAULT_DIRECT_SPACE);
    let dm_space_id =
        seed_verified_private_dm(h.env.store(), &h.con, DEFAULT_DIRECT_SPACE, now + 1);
    let chan_space = format!("chan:{dm_space_id}");

    // 1. Open phase ("research"), then close_bot_turn(Completed) WITHOUT sending SteveThinking(on: false).
    let turn_1 = TurnId::new("turn_phase_close_1");
    h.ch.live_turns()
        .open_bot_turn(
            &bound,
            Some(h.env.store()),
            OpenBotTurnParams {
                turn_id: turn_1.clone(),
                idempotency_key: IdempotencyKey::new("open_phase_close_1"),
                workspace_id: WS.to_owned(),
                connection_id: h.con.clone(),
                hub_space_id: dm_space_id.clone(),
                remote_space_id: dm_remote.clone(),
                space_kind: V2SpaceKind::Direct,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: None,
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: Some("zh-CN".to_owned()),
            },
            now + 2,
        )
        .await
        .expect("open turn_1");
    h.ch.live_turns().register_origin(&turn_1, "origin_P1");
    let ev_on = WorkLiveEvent::SteveThinking {
        on: true,
        ws: WorkspaceId::from(WS.to_owned()),
        space: Some(chan_space.clone()),
        mid: Some(MessageId::from("origin_P1".to_owned())),
        phase: Some("research".to_owned()),
        started_at: None,
        at: None,
    };
    assert_eq!(
        turn_router_v2::route_work_live_event(&h.ch, &ev_on).await,
        1
    );

    h.ch.live_turns()
        .close_bot_turn(
            &bound,
            Some(h.env.store()),
            &turn_1,
            CloseBotTurnParams {
                idempotency_key: IdempotencyKey::new("close_phase_close_1"),
                status: TurnTerminalStatus::Completed,
                final_markdown: Some("查完了。".to_owned()),
                error: None,
                usage: None,
                footer: None,
            },
            now + 3,
        )
        .await
        .expect("close turn_1");

    let stored_1 = driver.live_turn(&turn_1).expect("stored turn_1");
    let phase_finishes_1: Vec<_> = stored_1
        .events
        .iter()
        .filter(|(_, ev)| {
            matches!(
                ev,
                TurnEvent::ActivityFinished { activity_id, .. } if activity_id == "phase"
            )
        })
        .collect();
    assert_eq!(
        phase_finishes_1.len(),
        1,
        "close_bot_turn must explicitly emit ActivityFinished for still-open phase, got {:?}",
        stored_1.events
    );
    assert!(matches!(
        &phase_finishes_1[0].1,
        TurnEvent::ActivityFinished {
            status: ActivityStatus::Succeeded,
            ..
        }
    ));

    // Late Thinking(on: false) after turn removal is a harmless 0-event no-op.
    let ev_off_late = WorkLiveEvent::SteveThinking {
        on: false,
        ws: WorkspaceId::from(WS.to_owned()),
        space: Some(chan_space.clone()),
        mid: Some(MessageId::from("origin_P1".to_owned())),
        phase: None,
        started_at: None,
        at: None,
    };
    assert_eq!(
        turn_router_v2::route_work_live_event(&h.ch, &ev_off_late).await,
        0
    );

    // 2. When Thinking(on: false) already closed the phase, close_bot_turn must NOT emit a duplicate.
    let turn_2 = TurnId::new("turn_phase_close_2");
    h.ch.live_turns()
        .open_bot_turn(
            &bound,
            Some(h.env.store()),
            OpenBotTurnParams {
                turn_id: turn_2.clone(),
                idempotency_key: IdempotencyKey::new("open_phase_close_2"),
                workspace_id: WS.to_owned(),
                connection_id: h.con.clone(),
                hub_space_id: dm_space_id.clone(),
                remote_space_id: dm_remote.clone(),
                space_kind: V2SpaceKind::Direct,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: None,
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: Some("en-US".to_owned()),
            },
            now + 4,
        )
        .await
        .expect("open turn_2");
    h.ch.live_turns().register_origin(&turn_2, "origin_P2");
    assert_eq!(
        turn_router_v2::route_work_live_event(
            &h.ch,
            &WorkLiveEvent::SteveThinking {
                on: true,
                ws: WorkspaceId::from(WS.to_owned()),
                space: Some(chan_space.clone()),
                mid: Some(MessageId::from("origin_P2".to_owned())),
                phase: Some("answer".to_owned()),
                started_at: None,
                at: None,
            }
        )
        .await,
        1
    );
    assert_eq!(
        turn_router_v2::route_work_live_event(
            &h.ch,
            &WorkLiveEvent::SteveThinking {
                on: false,
                ws: WorkspaceId::from(WS.to_owned()),
                space: Some(chan_space.clone()),
                mid: Some(MessageId::from("origin_P2".to_owned())),
                phase: None,
                started_at: None,
                at: None,
            }
        )
        .await,
        1
    );
    h.ch.live_turns()
        .close_bot_turn(
            &bound,
            Some(h.env.store()),
            &turn_2,
            CloseBotTurnParams {
                idempotency_key: IdempotencyKey::new("close_phase_close_2"),
                status: TurnTerminalStatus::Completed,
                final_markdown: Some("Done.".to_owned()),
                error: None,
                usage: None,
                footer: None,
            },
            now + 5,
        )
        .await
        .expect("close turn_2");
    let stored_2 = driver.live_turn(&turn_2).expect("stored turn_2");
    let phase_finishes_2: usize = stored_2
        .events
        .iter()
        .filter(|(_, ev)| {
            matches!(
                ev,
                TurnEvent::ActivityFinished { activity_id, .. } if activity_id == "phase"
            )
        })
        .count();
    assert_eq!(phase_finishes_2, 1, "must not duplicate ActivityFinished");

    // 3. Failed turn with open phase emits ActivityFinished { status: Failed }.
    let turn_3 = TurnId::new("turn_phase_close_3");
    h.ch.live_turns()
        .open_bot_turn(
            &bound,
            Some(h.env.store()),
            OpenBotTurnParams {
                turn_id: turn_3.clone(),
                idempotency_key: IdempotencyKey::new("open_phase_close_3"),
                workspace_id: WS.to_owned(),
                connection_id: h.con.clone(),
                hub_space_id: dm_space_id,
                remote_space_id: dm_remote,
                space_kind: V2SpaceKind::Direct,
                existing_thread_id: None,
                trigger_locator: None,
                trigger_message_id: None,
                sender_account_id: None,
                requester: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                owner_principal_ids: vec![PrincipalId::new(DEFAULT_OWNER_ID)],
                task_id: None,
                placement: BotPlacementPolicy::default(),
                can_stop: true,
                locale: Some("en-US".to_owned()),
            },
            now + 6,
        )
        .await
        .expect("open turn_3");
    h.ch.live_turns().register_origin(&turn_3, "origin_P3");
    assert_eq!(
        turn_router_v2::route_work_live_event(
            &h.ch,
            &WorkLiveEvent::SteveThinking {
                on: true,
                ws: WorkspaceId::from(WS.to_owned()),
                space: Some(chan_space),
                mid: Some(MessageId::from("origin_P3".to_owned())),
                phase: Some("route".to_owned()),
                started_at: None,
                at: None,
            }
        )
        .await,
        1
    );
    h.ch.live_turns()
        .close_bot_turn(
            &bound,
            Some(h.env.store()),
            &turn_3,
            CloseBotTurnParams {
                idempotency_key: IdempotencyKey::new("close_phase_close_3"),
                status: TurnTerminalStatus::Failed,
                final_markdown: None,
                error: Some("boom".to_owned()),
                usage: None,
                footer: None,
            },
            now + 7,
        )
        .await
        .expect("close turn_3");
    let stored_3 = driver.live_turn(&turn_3).expect("stored turn_3");
    assert!(
        stored_3.events.iter().any(|(_, ev)| matches!(
            ev,
            TurnEvent::ActivityFinished {
                activity_id,
                status: ActivityStatus::Failed,
                ..
            } if activity_id == "phase"
        )),
        "failed turn must close open phase as Failed: {:?}",
        stored_3.events
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn delegated_mode_own_trigger_does_not_open_live_turn() {
    use steve_store::testkit::channels::seed;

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
    .provider(fake)
    .build();
    let flow = flow_setup
        .connections(conns.clone())
        .build(env.modules.clone(), Arc::new(LinearExecutor));
    let thread = Arc::new(RecordingThread::default());
    let ch = Channels::builder(env.modules.clone(), conns, Arc::new(flow))
        .thread(thread.clone())
        .build();
    let (own_con, _) =
        FakeChannel::seed_connection(env.store(), &caller(WS, ME), Some(DEFAULT_OWNER_ID))
            .expect("own connection");
    let now = ch.now();
    env.store()
        .write(|tx| {
            steve_channels::spaces::ensure_channel_settings(
                tx,
                WS,
                &own_con,
                steve_channels::spaces::Mode::Own,
                now,
            )
        })
        .expect("ensure own channel_settings");
    seed::connections::set_channel_trigger(
        env.store(),
        &serde_json::json!({
            "on": true, "words": ["/a"], "where": ["*"], "who": ["me"], "reply": "thread", "mark": true
        })
        .to_string(),
        &own_con,
    )
    .expect("set channel_trigger");
    let driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let bound =
        v2_session::register_v2_driver(&ch, WS, &own_con, driver.clone(), Duration::from_secs(5))
            .await
            .expect("register delegated driver");
    let dm_remote = RemoteSpaceId::new(DEFAULT_DIRECT_SPACE);
    let dm_space_id =
        seed_verified_private_dm(env.store(), &own_con, DEFAULT_DIRECT_SPACE, now + 1);

    let msg_loc =
        MessageLocator::from_platform(dm_remote, PlatformMessageId::new("om_own_trigger_1"));
    let out = inbound_v2::handle_envelope(
        &ch,
        WS,
        &bound,
        env_of(
            "ev_own_trigger_1",
            now + 2,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: msg_loc,
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                actor_origin: ActorOrigin::SelfManual,
                content: MessageContent::plain("/a 总结今天的待办"),
                created_at: TimestampMs::new(now + 2),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: Vec::new(),
                deleted: None,
            }),
        ),
    )
    .await
    .expect("handle_envelope");

    let InboundV2Outcome::StoredMessage {
        space_id,
        message_id,
        duplicate,
    } = out
    else {
        panic!("expected StoredMessage, got {out:?}");
    };
    assert_eq!(space_id, dm_space_id);
    assert!(!duplicate);

    let recorded_turns = thread.turns();
    assert_eq!(
        recorded_turns.len(),
        1,
        "owner /a command must be handed to Thread::say"
    );
    assert_eq!(recorded_turns[0].space, format!("chan:{dm_space_id}"));
    assert!(
        driver.live_turns().is_empty(),
        "/a Mode::Own must NEVER open a Bot live turn card, got {:?}",
        driver.live_turns()
    );
    let rx = env
        .store()
        .read(|r| steve_store::channel_message_repo::reactions::get(r, &message_id))
        .unwrap()
        .expect("/a Mode::Own must place ack reaction instead of live turn card");
    assert_eq!(rx.state, "ack", "{rx:?}");

    let forwarded = turn_router_v2::route_work_live_event(
        &ch,
        &WorkLiveEvent::SteveThinking {
            on: true,
            ws: WorkspaceId::from(WS.to_owned()),
            space: Some(format!("chan:{dm_space_id}")),
            mid: Some(MessageId::from("m_fake_turn".to_owned())),
            phase: Some("route".to_owned()),
            started_at: None,
            at: None,
        },
    )
    .await;
    assert_eq!(
        forwarded, 0,
        "/a space without live turn must drop WorkLiveEvent"
    );
}
