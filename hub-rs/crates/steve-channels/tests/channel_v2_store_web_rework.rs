//! Regression tests for #788 Lane W (store/web backend contracts):
//! - B2 + runtime S7: `messages::hydrate_v2` projects structured `EmojiRef` reactions on BOTH
//!   inbound and outbound messages without leaking `"custom:..."` storage keys.
//! - B3 + runtime S7: `media::collect_v2_attachments` + `media::present` + `media::fetch_for_viewer`
//!   normalize audio/video/sticker to proxyable file resources, strip all provider keys (even on
//!   non-resource entries), and preserve `CardAction::Link` for `decide::action_link`.

#[path = "support/digest_env.rs"]
mod digest_env;

use std::sync::{Arc, Mutex};

use digest_env::TestEnv;
use serde_json::{Value, json};
use steve_channel_api::{
    ActionId, ActorOrigin, AssetId, AttachmentRef, CardAction, CardActionStyle, CardHeader,
    CardTone, ContentBlock, EmojiRef, EventId, InboundEnvelope, InboundEvent, MediaKind,
    MessageContent, MessageContentUpdatedEvent, MessageCreatedEvent, MessageEditedEvent,
    MessageLocator, MessageReactionSummary, PrincipalId, PrincipalRef, ReactionChangedEvent,
    ReactionOp, SemanticCard, TimestampMs,
};
use steve_channels::channel::{HandleRef, InboundMessage, MessageRef};
use steve_channels::drivers::BoundDriver;
use steve_channels::ext::{MediaError, MediaFetch};
use steve_channels::fake::channel::FakeChannel;
use steve_channels::fake::v2::{CapabilityProfile, DEFAULT_GROUP_SPACE, FakeChannelDriver};
use steve_channels::inbound_v2::{self, InboundV2Outcome};
use steve_channels::media::{self, Limits};
use steve_channels::{Channels, SpaceKind, decide, messages};
use steve_flow::testkit::FakeCore;
use steve_flow::{FlowSetup, LinearExecutor};
use steve_modules::accounts::connections::{self, ConnCx, Connections, ConnectionsConfig};
use steve_modules::testkit::{ME, WS, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_store::base::Viewer;
use steve_store::channel_message_repo::v2::{SentOutboundV2, record_sent_v2};
use tempfile::TempDir;

const SAMPLE_AUDIO: &[u8] = b"OggS\x00\x02sample-voice-bytes";
const SAMPLE_VIDEO: &[u8] = b"\x00\x00\x00\x18ftypmp42sample-video";
const SAMPLE_STICKER: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRsticker";

#[derive(Default)]
struct RecordingMedia(Mutex<Vec<(String, bool)>>);

#[async_trait::async_trait]
impl MediaFetch for RecordingMedia {
    fn adapter_id(&self) -> &str {
        FakeChannel::ID
    }

    async fn download(
        &self,
        _: &ConnCx,
        _: &MessageRef,
        key: &str,
        image: bool,
        _: usize,
    ) -> Result<Vec<u8>, MediaError> {
        self.0.lock().unwrap().push((key.to_owned(), image));
        match key {
            "secret_audio_key" => Ok(SAMPLE_AUDIO.to_vec()),
            "secret_video_key" => Ok(SAMPLE_VIDEO.to_vec()),
            "secret_sticker_dl_key" => Ok(SAMPLE_STICKER.to_vec()),
            _ => Err(MediaError::NotFound),
        }
    }
}

struct Harness {
    env: TestEnv,
    _keys: TempDir,
    fake: Arc<FakeChannel>,
    media: Arc<RecordingMedia>,
    ch: Channels,
    con: String,
    bound: Arc<BoundDriver>,
}

async fn setup() -> Harness {
    let core = Arc::new(FakeCore::default());
    let flow_setup = FlowSetup::new(core.clone());
    let env = TestEnv::new(|r| {
        flow_setup.register(r);
        connections::register(r);
    });
    *core.store.lock().unwrap() = Some(env.store().clone());
    let keys = tempfile::tempdir().expect("tmp");
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).expect("keys")),
    );
    let fake = Arc::new(FakeChannel::new());
    let media = Arc::new(RecordingMedia::default());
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
        .adapter(fake.clone())
        .media(media.clone())
        .build();
    let (con, _) =
        FakeChannel::seed_connection(env.store(), &caller(WS, ME), None).expect("connection");
    let driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let bound = steve_channels::v2_session::register_v2_driver(
        &ch,
        WS,
        &con,
        driver,
        std::time::Duration::from_secs(5),
    )
    .await
    .expect("register v2 driver");
    Harness {
        env,
        _keys: keys,
        fake,
        media,
        ch,
        con,
        bound,
    }
}

fn envelope(id: &str, ts: i64, payload: InboundEvent) -> InboundEnvelope {
    InboundEnvelope {
        event_id: EventId::new(id),
        cursor: None,
        occurred_at: TimestampMs::new(ts),
        time_precision_ms: 1,
        received_at: TimestampMs::new(ts),
        payload,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn hydrate_v2_projects_inbound_custom_and_outbound_unicode_reactions_without_custom_prefix() {
    let h = setup().await;
    let now = h.ch.now();

    // 1. Ingest a real v2 inbound message.
    let in_loc = MessageLocator::both(DEFAULT_GROUP_SPACE, "src_in_1", "plat_in_1");
    let created = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_msg_1",
            now,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: in_loc.clone(),
                sender: PrincipalRef::human("u_alice", "Alice"),
                actor_origin: ActorOrigin::Peer,
                thread_id: None,
                root_locator: None,
                reply_to: None,
                content: MessageContent::plain("Hello team"),
                created_at: TimestampMs::new(now),
                edited_at: None,
                deleted: None,
                reactions: vec![],
                mentions_self: false,
                is_backfill: false,
            }),
        ),
    )
    .await
    .expect("handle inbound message");
    let (space_id, in_msg_id) = match created {
        InboundV2Outcome::StoredMessage {
            space_id,
            message_id,
            ..
        } => (space_id, message_id),
        other => panic!("expected StoredMessage, got {other:?}"),
    };

    // 2. Record a real v2 outbound message in the same space.
    let out_msg_id = "cm_out_v2_1";
    let out_loc = MessageLocator::both(DEFAULT_GROUP_SPACE, "src_out_1", "plat_out_1");
    h.env
        .store()
        .write(|w| {
            record_sent_v2(
                w,
                &SentOutboundV2 {
                    id: out_msg_id,
                    ws: WS,
                    connection_id: &h.con,
                    space_id: &space_id,
                    thread_key: None,
                    reply_to_external: None,
                    reply_to_message_id: Some(&in_msg_id),
                    sender_account_id: None,
                    on_behalf: "persona",
                    content: &MessageContent::plain("Shipped to staging!"),
                    platform_id: Some("plat_out_1"),
                    source_id: Some("src_out_1"),
                    sent_at: now + 100,
                },
            )
        })
        .expect("record outbound v2");

    // 3. Deliver a custom emoji reaction on the inbound message AND a unicode reaction on the outbound message.
    let in_rx = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_rx_in",
            now + 200,
            InboundEvent::ReactionChanged(ReactionChangedEvent {
                target: in_loc,
                actor: PrincipalRef::human("u_bob", "Bob"),
                actor_origin: ActorOrigin::Peer,
                emoji: EmojiRef::Custom {
                    key: "THUMBSUP".into(),
                    shortcode: "thumbsup".into(),
                    asset: None,
                },
                op: ReactionOp::Add,
                reaction_id: None,
            }),
        ),
    )
    .await
    .expect("inbound custom reaction");
    assert!(matches!(
        in_rx,
        InboundV2Outcome::ReactionRecorded { matched: true, .. }
    ));

    let out_rx = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_rx_out",
            now + 300,
            InboundEvent::ReactionChanged(ReactionChangedEvent {
                target: out_loc,
                actor: PrincipalRef::human("u_alice", "Alice"),
                actor_origin: ActorOrigin::Peer,
                emoji: EmojiRef::Unicode {
                    glyph: "🎉".into()
                },
                op: ReactionOp::Add,
                reaction_id: None,
            }),
        ),
    )
    .await
    .expect("outbound unicode reaction");
    assert!(matches!(
        out_rx,
        InboundV2Outcome::ReactionRecorded { matched: true, .. }
    ));

    // 4. Read via production messages::get and messages::page.
    let got_in = messages::get(h.env.store(), &in_msg_id)
        .expect("get inbound")
        .expect("inbound exists");
    assert_eq!(got_in.reactions.len(), 1);
    assert_eq!(got_in.reactions[0].emoji, ":thumbsup:");
    assert!(
        !got_in.reactions[0].emoji.starts_with("custom:"),
        "must not expose raw custom: storage key"
    );
    assert_eq!(
        got_in.reactions[0].emoji_ref,
        Some(EmojiRef::Custom {
            key: "THUMBSUP".into(),
            shortcode: "thumbsup".into(),
            asset: None,
        })
    );

    let got_out = messages::get(h.env.store(), out_msg_id)
        .expect("get outbound")
        .expect("outbound exists");
    assert_eq!(
        got_out.reactions.len(),
        1,
        "outbound reactions must be projected by hydrate_v2"
    );
    assert_eq!(got_out.reactions[0].emoji, "🎉");
    assert_eq!(
        got_out.reactions[0].emoji_ref,
        Some(EmojiRef::Unicode {
            glyph: "🎉".into()
        })
    );

    let page = messages::page(h.env.store(), &space_id, ME, None, 10).expect("page");
    let page_out = page
        .iter()
        .find(|m| m.id == out_msg_id)
        .expect("out in page");
    assert_eq!(page_out.reactions.len(), 1);
    assert_eq!(page_out.reactions[0].emoji, "🎉");
}

#[tokio::test(flavor = "multi_thread")]
async fn v2_audio_video_sticker_proxy_without_key_leak_and_preserve_card_links() {
    let h = setup().await;
    h.fake.space(
        "oc_media_v2",
        "Media Group",
        SpaceKind::Group,
        false,
        &[("u_a", "Alice")],
    );

    let make_att = |id: &str, kind: MediaKind, name: &str, downloadable: bool| AttachmentRef {
        asset_id: AssetId::new(id),
        kind,
        downloadable,
        name: Some(name.into()),
        mime: None,
        size_bytes: Some(128),
        width: None,
        height: None,
        duration_ms: None,
        is_voice_note: kind == MediaKind::Audio,
        transcript: None,
        caption: None,
    };

    let blocks = vec![
        ContentBlock::Attachment {
            attachment: make_att("secret_audio_key", MediaKind::Audio, "voice.ogg", true),
        },
        ContentBlock::Attachment {
            attachment: make_att("secret_video_key", MediaKind::Video, "clip.mp4", true),
        },
        ContentBlock::Attachment {
            attachment: make_att(
                "secret_sticker_dl_key",
                MediaKind::Sticker,
                "cheer.png",
                true,
            ),
        },
        ContentBlock::Attachment {
            attachment: make_att(
                "secret_sticker_no_key",
                MediaKind::Sticker,
                "locked.webp",
                false,
            ),
        },
        ContentBlock::Card {
            card: SemanticCard {
                header: Some(CardHeader {
                    title: "Release Gate".into(),
                    subtitle: None,
                    tone: CardTone::Success,
                }),
                body: vec![],
                fields: vec![],
                actions: vec![
                    CardAction::Button {
                        action_id: ActionId::new("ok"),
                        label: "Ack".into(),
                        style: CardActionStyle::Primary,
                        disabled: false,
                    },
                    CardAction::Link {
                        label: "View Report".into(),
                        url: "https://reports.example.test/build/42".into(),
                    },
                ],
                footer: None,
            },
        },
    ];

    let mut atts = media::collect_v2_attachments(&blocks);
    // Also inject a legacy unknown non-resource entry carrying a `key` to prove present_source strips it.
    atts.push(json!({"type": "custom_widget", "key": "secret_non_resource_key", "label": "x"}));

    assert_eq!(
        decide::action_link(&Value::Array(atts.clone())).as_deref(),
        Some("https://reports.example.test/build/42")
    );

    let mut inbound = InboundMessage::text(
        "oc_media_v2",
        "m_media_1",
        HandleRef::new(FakeChannel::ID, "u_a"),
        "media bundle",
        h.ch.now(),
    );
    inbound.attachments = atts;
    let stored =
        h.ch.on_inbound(WS, &h.con, inbound)
            .await
            .expect("store media inbound");
    let msg_id = stored.message_id;

    // Public presentation must NEVER leak any provider `key` and must emit proxy URLs for downloadable audio/video/sticker.
    let got = messages::get(h.env.store(), &msg_id)
        .expect("get msg")
        .expect("msg exists");
    let serialized = serde_json::to_string(&got.attachments).expect("json");
    assert!(
        !serialized.contains("secret_"),
        "provider key leaked in public attachments: {serialized}"
    );
    let arr = got.attachments.as_array().expect("attachments array");
    assert_eq!(arr.len(), 6);
    assert_eq!(arr[0]["type"], "file");
    assert_eq!(arr[0]["kind"], "audio");
    assert_eq!(
        arr[0]["url"],
        format!("/api/chan-messages/{msg_id}/resources/0")
    );
    assert_eq!(arr[1]["type"], "file");
    assert_eq!(arr[1]["kind"], "video");
    assert_eq!(
        arr[1]["url"],
        format!("/api/chan-messages/{msg_id}/resources/1")
    );
    assert_eq!(arr[2]["type"], "file");
    assert_eq!(arr[2]["kind"], "sticker");
    assert_eq!(
        arr[2]["url"],
        format!("/api/chan-messages/{msg_id}/resources/2")
    );
    assert_eq!(arr[3]["type"], "file");
    assert_eq!(arr[3]["kind"], "sticker");
    assert_eq!(arr[3]["unavailable"], "sticker");
    assert!(arr[3].get("url").is_none());
    assert_eq!(arr[4]["type"], "card");
    assert_eq!(arr[5]["type"], "custom_widget");
    assert!(arr[5].get("key").is_none());

    // Proxy download works for audio, video, AND downloadable sticker; rejects non-downloadable sticker.
    let viewer = Viewer::bare(WS, ME);
    let aud = media::fetch_for_viewer(&h.ch, &viewer, &msg_id, 0, Limits::default())
        .await
        .expect("download audio");
    assert_eq!(aud.bytes, SAMPLE_AUDIO);
    let vid = media::fetch_for_viewer(&h.ch, &viewer, &msg_id, 1, Limits::default())
        .await
        .expect("download video");
    assert_eq!(vid.bytes, SAMPLE_VIDEO);
    let stk = media::fetch_for_viewer(&h.ch, &viewer, &msg_id, 2, Limits::default())
        .await
        .expect("download sticker");
    assert_eq!(stk.bytes, SAMPLE_STICKER);
    assert_eq!(stk.mime, "image/png");
    let stk_blocked = media::fetch_for_viewer(&h.ch, &viewer, &msg_id, 3, Limits::default())
        .await
        .expect_err("non-downloadable sticker blocked");
    assert_eq!(stk_blocked, MediaError::Sticker);

    assert_eq!(h.media.0.lock().unwrap().len(), 3);
}

/// R2-B3 / NB1 + NS1 + F3 regression:
/// - `conv_record::record` (default, `before`, `after`, and `around`) MUST hydrate `content_v2`,
///   `kind: "system_notice"`, `edited_at`, `deleted_at`, and inbound/outbound `reactions` (with
///   structured `emoji_ref` and zero `custom:` prefix);
/// - NS1: `sender.avatar` strips legacy external `https://` URLs on `channel.v2` spaces while
///   preserving same-origin `/api/parties/{id}/avatar` and Hub `file`;
/// - F3: `channel_message_repo::v2::apply_edit` is a no-op on already-purged rows (`purged IS NOT NULL`).
#[tokio::test(flavor = "multi_thread")]
async fn r2_b3_conv_record_hydrates_v2_fields_reactions_sanitized_avatars_and_purged_edit_guard() {
    use steve_channel_api::{
        DeleteReason, MessageDeletedEvent, MessageEditedEvent, RemoteSpaceId, SystemNoticeEvent,
        SystemNoticeKind,
    };
    use steve_channels::conv_record::{self, RecordQuery};
    use steve_store::channel_message_repo::v2 as cm_v2;
    use steve_store::channel_spaces::v2 as space_v2;

    let h = setup().await;
    let now = h.ch.now();

    // 1. Ingest inbound message 1 (will be edited + reacted with custom emoji).
    let loc1 = MessageLocator::both(DEFAULT_GROUP_SPACE, "src_rec_1", "plat_rec_1");
    let InboundV2Outcome::StoredMessage {
        space_id,
        message_id: msg1_id,
        ..
    } = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_rec_1",
            now,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: loc1.clone(),
                sender: PrincipalRef::human("u_alice_rec", "Alice"),
                actor_origin: ActorOrigin::Peer,
                thread_id: None,
                root_locator: None,
                reply_to: None,
                content: MessageContent::plain("Original v2 message"),
                created_at: TimestampMs::new(now),
                edited_at: None,
                deleted: None,
                reactions: vec![],
                mentions_self: false,
                is_backfill: false,
            }),
        ),
    )
    .await
    .expect("msg 1")
    else {
        panic!("expected StoredMessage");
    };

    // Mark space as v2 and inject a legacy external https:// avatar URL on Alice's party to verify NS1.
    h.env
        .store()
        .write(|w| -> steve_store::Result<()> {
            space_v2::update_meta(
                w,
                WS,
                &space_id,
                &space_v2::SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    external_boundary: steve_channel_api::ExternalBoundary::InternalOnly,
                    members_complete: false,
                    member_count: Some(2),
                    human_member_count: Some(1),
                    bot_member_count: Some(1),
                    verified_conn: None,
                },
                steve_types::SpaceEventKind::Data,
                now,
            )?;
            let m = steve_store::channel_message_repo::projection::get(w, &msg1_id)?.unwrap();
            if let Some(pid) = m.sender_party_id.as_deref() {
                steve_store::Contacts::new(w).set_avatar(
                    pid,
                    &json!({"url": "https://cdn.example.invalid/tracker.png", "seed": "alice"}),
                )?;
            }
            Ok(())
        })
        .expect("mark v2 + legacy avatar");

    // Edit msg 1 and attach custom reaction.
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_rec_1_edit",
            now + 10,
            InboundEvent::MessageEdited(MessageEditedEvent {
                target: loc1.clone(),
                revision: Some(2),
                editor: None,
                actor_origin: ActorOrigin::Peer,
                new_content: MessageContent::plain("Edited v2 message"),
                edited_at: TimestampMs::new(now + 10),
            }),
        ),
    )
    .await
    .expect("edit msg 1");
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_rec_1_rx",
            now + 20,
            InboundEvent::ReactionChanged(ReactionChangedEvent {
                target: loc1.clone(),
                actor: PrincipalRef::human("u_bob_rec", "Bob"),
                actor_origin: ActorOrigin::Peer,
                emoji: EmojiRef::Custom {
                    key: "THUMBSUP".into(),
                    shortcode: "thumbsup".into(),
                    asset: None,
                },
                op: ReactionOp::Add,
                reaction_id: None,
            }),
        ),
    )
    .await
    .expect("rx msg 1");

    // 2. System notice at now + 100.
    let InboundV2Outcome::SystemNotice {
        message_id: sys_id, ..
    } = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_rec_sys",
            now + 100,
            InboundEvent::SystemNotice(SystemNoticeEvent {
                space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                thread_id: None,
                notice_kind: SystemNoticeKind::MemberJoined,
                actor: Some(PrincipalRef::human("u_alice_rec", "Alice")),
                content: MessageContent::plain("Alice joined the chat"),
            }),
        ),
    )
    .await
    .expect("sys notice")
    else {
        panic!("expected SystemNotice for system notice");
    };

    // 3. Outbound message at now + 200 with unicode reaction.
    let out_id = "cm_rec_out_1";
    let out_loc = MessageLocator::both(DEFAULT_GROUP_SPACE, "src_rec_out_1", "plat_rec_out_1");
    h.env
        .store()
        .write(|w| {
            record_sent_v2(
                w,
                &SentOutboundV2 {
                    id: out_id,
                    ws: WS,
                    connection_id: &h.con,
                    space_id: &space_id,
                    thread_key: None,
                    reply_to_external: None,
                    reply_to_message_id: Some(&msg1_id),
                    sender_account_id: None,
                    on_behalf: "persona",
                    content: &MessageContent::plain("Outbound reply"),
                    platform_id: Some("plat_rec_out_1"),
                    source_id: Some("src_rec_out_1"),
                    sent_at: now + 200,
                },
            )
        })
        .expect("record out");
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_rec_out_rx",
            now + 210,
            InboundEvent::ReactionChanged(ReactionChangedEvent {
                target: out_loc,
                actor: PrincipalRef::human("u_alice_rec", "Alice"),
                actor_origin: ActorOrigin::Peer,
                emoji: EmojiRef::Unicode {
                    glyph: "🎉".into()
                },
                op: ReactionOp::Add,
                reaction_id: None,
            }),
        ),
    )
    .await
    .expect("out rx");

    // 4. Recalled message at now + 300.
    let del_loc = MessageLocator::both(DEFAULT_GROUP_SPACE, "src_rec_del", "plat_rec_del");
    let InboundV2Outcome::StoredMessage {
        message_id: del_id, ..
    } = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_rec_del_create",
            now + 300,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: del_loc.clone(),
                sender: PrincipalRef::human("u_alice_rec", "Alice"),
                actor_origin: ActorOrigin::Peer,
                thread_id: None,
                root_locator: None,
                reply_to: None,
                content: MessageContent::plain("To be recalled"),
                created_at: TimestampMs::new(now + 300),
                edited_at: None,
                deleted: None,
                reactions: vec![],
                mentions_self: false,
                is_backfill: false,
            }),
        ),
    )
    .await
    .expect("del create")
    else {
        panic!("expected StoredMessage");
    };
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_rec_del_event",
            now + 310,
            InboundEvent::MessageDeleted(MessageDeletedEvent {
                target: del_loc,
                actor: None,
                actor_origin: ActorOrigin::Peer,
                reason: DeleteReason::RecalledBySender,
                deleted_at: TimestampMs::new(now + 310),
            }),
        ),
    )
    .await
    .expect("del event");

    let viewer = Viewer::bare(WS, ME);
    let conv = steve_channels::conversations::conv_space(&space_id);
    let find_rec = |body: &Value, id: &str| -> Value {
        body["records"]
            .as_array()
            .expect("records array")
            .iter()
            .find(|r| r["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("record {id} missing from {body}"))
    };

    // Query A: default page (uses `page_before_on`).
    let default_page = conv_record::record(
        h.env.store(),
        WS,
        &viewer,
        &conv,
        &RecordQuery {
            before: None,
            before_id: None,
            after: None,
            after_id: None,
            around: None,
            limit: Some(20),
            ..Default::default()
        },
    )
    .expect("default record page");

    let r1 = find_rec(&default_page, &msg1_id);
    assert_eq!(r1["edited_at"], json!(now + 10));
    assert_eq!(r1["content_v2"]["plain_fallback"], "Edited v2 message");
    assert_eq!(r1["reactions"][0]["emoji"], ":thumbsup:");
    assert_eq!(r1["reactions"][0]["emoji_ref"]["kind"], "custom");
    assert!(
        r1["sender"]["avatar"].get("url").is_none(),
        "NS1: legacy external https:// sender avatar URL must be stripped on v2 space: {}",
        r1["sender"]["avatar"]
    );

    let r_sys = find_rec(&default_page, &sys_id);
    assert_eq!(r_sys["kind"], "system_notice");
    assert_eq!(
        r_sys["content_v2"]["plain_fallback"],
        "Alice joined the chat"
    );

    let r_out = find_rec(&default_page, out_id);
    assert_eq!(r_out["reactions"][0]["emoji"], "🎉");
    assert_eq!(r_out["reactions"][0]["emoji_ref"]["kind"], "unicode");

    let r_del = find_rec(&default_page, &del_id);
    assert_eq!(r_del["deleted_at"], json!(now + 310));

    // Query B: `around` anchor query (uses `get_in_space_on` + `page_before_on` + `page_after_on`).
    let around_page = conv_record::record(
        h.env.store(),
        WS,
        &viewer,
        &conv,
        &RecordQuery {
            before: None,
            before_id: None,
            after: None,
            after_id: None,
            around: Some(sys_id.clone()),
            limit: Some(10),
            ..Default::default()
        },
    )
    .expect("around record page");
    assert_eq!(
        find_rec(&around_page, &msg1_id)["reactions"][0]["emoji"],
        ":thumbsup:"
    );
    assert_eq!(find_rec(&around_page, &sys_id)["kind"], "system_notice");
    assert_eq!(
        find_rec(&around_page, out_id)["reactions"][0]["emoji"],
        "🎉"
    );

    // Query C: `before` cursor query (uses `page_before_on`).
    let before_page = conv_record::record(
        h.env.store(),
        WS,
        &viewer,
        &conv,
        &RecordQuery {
            before: Some(now + 200),
            before_id: Some(out_id.to_owned()),
            after: None,
            after_id: None,
            around: None,
            limit: Some(10),
            ..Default::default()
        },
    )
    .expect("before record page");
    assert_eq!(
        find_rec(&before_page, &msg1_id)["reactions"][0]["emoji"],
        ":thumbsup:"
    );
    assert_eq!(find_rec(&before_page, &sys_id)["kind"], "system_notice");

    // Query D: `after` cursor query (uses `page_after_on`).
    let after_page = conv_record::record(
        h.env.store(),
        WS,
        &viewer,
        &conv,
        &RecordQuery {
            before: None,
            before_id: None,
            after: Some(now),
            after_id: Some(msg1_id.clone()),
            around: None,
            limit: Some(10),
            ..Default::default()
        },
    )
    .expect("after record page");
    assert_eq!(find_rec(&after_page, &sys_id)["kind"], "system_notice");
    assert_eq!(find_rec(&after_page, out_id)["reactions"][0]["emoji"], "🎉");

    // F3: `apply_edit` on a purged row MUST be a no-op (`Ok(None)`) and never rewrite text/content_json.
    steve_store::testkit::channels::seed::messages::mark_message_purged(h.env.store(), &msg1_id)
        .expect("mark purged");
    let late_edit = h
        .env
        .store()
        .write(|w| {
            cm_v2::apply_edit(
                w,
                WS,
                &h.con,
                &space_id,
                &loc1,
                &MessageContent::plain("Should never resurrect purged row"),
                now + 999,
            )
        })
        .expect("apply_edit on purged");
    assert!(
        late_edit.is_none(),
        "F3: apply_edit must not update already-purged chan_messages rows"
    );
    let after_purge = messages::get(h.env.store(), &msg1_id)
        .expect("get purged")
        .expect("row exists");
    assert!(after_purge.content_v2.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn conversation_list_projects_structured_previews_for_system_and_unsupported_messages() {
    use steve_channel_api::{
        RemoteSpaceId, SystemNoticeEvent, SystemNoticeKind, UnsupportedBlock, UnsupportedCategory,
    };
    use steve_channels::conversations::{self, ListQuery};

    let h = setup().await;
    let now = h.ch.now();
    let viewer = Viewer::bare(WS, ME);
    let fetch_row = |space_id: &str| {
        conversations::list_page(
            h.env.store(),
            WS,
            &viewer,
            &ListQuery::default(),
            h.ch.now(),
        )
        .expect("list_page")
        .conversations
        .into_iter()
        .find(|c| c["space_id"] == space_id)
        .unwrap_or_else(|| panic!("conversation row missing for {space_id}"))
    };

    // 1. Legacy/already-stored MessageCreated carrying untitled UnsupportedCategory::System from a
    //    system chatter ("系统消息"): emits structured `unsupported/system` and clears `last_sender_name`.
    let legacy_sys = MessageContent::unsupported(UnsupportedBlock {
        platform_type: "system".into(),
        category: UnsupportedCategory::System,
        title: None,
        summary: Some("Feishu system message".into()),
        native_url: None,
    });
    let InboundV2Outcome::StoredMessage { space_id, .. } = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_prev_legacy_sys",
            now + 100,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_source(DEFAULT_GROUP_SPACE, "src_prev_1"),
                sender: PrincipalRef::human("0", "系统消息"),
                actor_origin: ActorOrigin::Peer,
                thread_id: None,
                root_locator: None,
                reply_to: None,
                content: legacy_sys,
                created_at: TimestampMs::new(now + 100),
                edited_at: None,
                deleted: None,
                reactions: vec![],
                mentions_self: false,
                is_backfill: false,
            }),
        ),
    )
    .await
    .expect("legacy sys") else {
        panic!("expected StoredMessage");
    };
    let row = fetch_row(&space_id);
    assert_eq!(row["last_sender_name"], Value::Null);
    assert_eq!(
        row["last_preview"],
        json!({"kind": "unsupported", "category": "system", "platform_type": "system"})
    );
    let search_hits = conversations::list_page(
        h.env.store(),
        WS,
        &viewer,
        &ListQuery {
            q: Some("Feishu system".into()),
            ..ListQuery::default()
        },
        h.ch.now(),
    )
    .expect("search list_page");
    let search_row = search_hits
        .conversations
        .into_iter()
        .find(|c| c["space_id"] == space_id)
        .expect("legacy sys found via LIST_SEARCH_CTE");
    assert_eq!(search_row["last_sender_name"], Value::Null);
    assert_eq!(
        search_row["last_preview"],
        json!({"kind": "unsupported", "category": "system", "platform_type": "system"})
    );

    // 2. Untitled SystemNotice emits structured `{kind: "system_notice"}` (no raw English fallback text).
    let untitled_sys = MessageContent::unsupported(UnsupportedBlock {
        platform_type: "feishu_system_99".into(),
        category: UnsupportedCategory::System,
        title: None,
        summary: Some("Feishu system notice (type 99)".into()),
        native_url: None,
    });
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_prev_sys_untitled",
            now + 200,
            InboundEvent::SystemNotice(SystemNoticeEvent {
                space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                thread_id: None,
                notice_kind: SystemNoticeKind::Other,
                actor: None,
                content: untitled_sys,
            }),
        ),
    )
    .await
    .expect("untitled sys notice");
    let row = fetch_row(&space_id);
    assert_eq!(row["last_sender_name"], Value::Null);
    assert_eq!(row["last_preview"], json!({"kind": "system_notice"}));

    // 3. Resolved SystemNotice preserves real text with null `last_sender_name`.
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_prev_sys_resolved",
            now + 300,
            InboundEvent::SystemNotice(SystemNoticeEvent {
                space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                thread_id: None,
                notice_kind: SystemNoticeKind::MemberJoined,
                actor: Some(PrincipalRef::human("u_alice", "Alice")),
                content: MessageContent::plain("Alice 邀请 Bob 加入群聊"),
            }),
        ),
    )
    .await
    .expect("resolved sys notice");
    let row = fetch_row(&space_id);
    assert_eq!(row["last_sender_name"], Value::Null);
    assert_eq!(
        row["last_preview"],
        json!({"kind": "system_notice", "text": "Alice 邀请 Bob 加入群聊"})
    );

    // 4. Peer financial unsupported block without title preserves sender name & emits category.
    let hongbao = MessageContent::unsupported(UnsupportedBlock {
        platform_type: "hongbao".into(),
        category: UnsupportedCategory::Financial,
        title: None,
        summary: Some("Feishu hongbao message".into()),
        native_url: None,
    });
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_prev_hongbao",
            now + 400,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_source(DEFAULT_GROUP_SPACE, "src_prev_4"),
                sender: PrincipalRef::human("u_lilei", "李雷"),
                actor_origin: ActorOrigin::Peer,
                thread_id: None,
                root_locator: None,
                reply_to: None,
                content: hongbao,
                created_at: TimestampMs::new(now + 400),
                edited_at: None,
                deleted: None,
                reactions: vec![],
                mentions_self: false,
                is_backfill: false,
            }),
        ),
    )
    .await
    .expect("hongbao");
    let row = fetch_row(&space_id);
    assert_eq!(row["last_sender_name"], "李雷");
    assert_eq!(
        row["last_preview"],
        json!({"kind": "unsupported", "category": "financial", "platform_type": "hongbao"})
    );

    // 5. Peer unsupported block with real title keeps title in structured `last_preview`.
    let vote = MessageContent::unsupported(UnsupportedBlock {
        platform_type: "custom_vote".into(),
        category: UnsupportedCategory::AppObject,
        title: Some("Team Lunch Poll".into()),
        summary: Some("3 options".into()),
        native_url: None,
    });
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_prev_vote",
            now + 500,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_source(DEFAULT_GROUP_SPACE, "src_prev_5"),
                sender: PrincipalRef::human("u_lilei", "李雷"),
                actor_origin: ActorOrigin::Peer,
                thread_id: None,
                root_locator: None,
                reply_to: None,
                content: vote,
                created_at: TimestampMs::new(now + 500),
                edited_at: None,
                deleted: None,
                reactions: vec![],
                mentions_self: false,
                is_backfill: false,
            }),
        ),
    )
    .await
    .expect("vote");
    let row = fetch_row(&space_id);
    assert_eq!(row["last_sender_name"], "李雷");
    assert_eq!(
        row["last_preview"],
        json!({
            "kind": "unsupported",
            "category": "app_object",
            "platform_type": "custom_vote",
            "title": "Team Lunch Poll"
        })
    );

    // 6. Normal plain message omits `last_preview`.
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_prev_plain",
            now + 600,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_source(DEFAULT_GROUP_SPACE, "src_prev_6"),
                sender: PrincipalRef::human("u_lilei", "李雷"),
                actor_origin: ActorOrigin::Peer,
                thread_id: None,
                root_locator: None,
                reply_to: None,
                content: MessageContent::plain("正常文本消息"),
                created_at: TimestampMs::new(now + 600),
                edited_at: None,
                deleted: None,
                reactions: vec![],
                mentions_self: false,
                is_backfill: false,
            }),
        ),
    )
    .await
    .expect("plain");
    let row = fetch_row(&space_id);
    assert_eq!(row["last_text"], "正常文本消息");
    assert_eq!(row["last_sender_name"], "李雷");
    assert!(row.get("last_preview").is_none(), "{row}");
}

#[tokio::test(flavor = "multi_thread")]
async fn history_reactions_persist_and_monotonic_upsert_prevents_resurrection() {
    use steve_store::channel_message_repo::v2::{self as cm_v2, UpsertReactionV2};

    let h = setup().await;
    let now = h.ch.now();
    let loc = MessageLocator::from_source(DEFAULT_GROUP_SPACE, "7715418368450235637");

    // 1. Fresh `MessageCreated` carrying `reactions` persists immediately (`count = 1`, 👌).
    let fresh = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_hist_fresh",
            now,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: loc.clone(),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("u_bob", "Bob"),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("Shipping check"),
                created_at: TimestampMs::new(now),
                edited_at: None,
                mentions_self: false,
                is_backfill: true,
                reactions: vec![MessageReactionSummary {
                    emoji: EmojiRef::unicode("👍"),
                    count: 1,
                    reactors: vec![PrincipalId::from("u_bob")],
                    reactor_profiles: Vec::new(),
                    includes_self: false,
                }],
                deleted: None,
            }),
        ),
    )
    .await
    .expect("fresh history message");
    let InboundV2Outcome::StoredMessage {
        space_id,
        message_id,
        duplicate: false,
    } = fresh
    else {
        panic!("expected fresh StoredMessage, got {fresh:?}");
    };
    let got1 = messages::get(h.env.store(), &message_id)
        .expect("get")
        .expect("row");
    assert_eq!(got1.reactions.len(), 1);
    assert_eq!(got1.reactions[0].emoji, "👍");

    // 2. Duplicate re-read (`list_history`) carrying an extra reactor (`u_carol`) ALSO persists.
    let dup = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_hist_dup",
            now,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: loc.clone(),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("u_bob", "Bob"),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("Shipping check"),
                created_at: TimestampMs::new(now),
                edited_at: None,
                mentions_self: false,
                is_backfill: true,
                reactions: vec![MessageReactionSummary {
                    emoji: EmojiRef::unicode("👍"),
                    count: 2,
                    reactors: vec![PrincipalId::from("u_bob"), PrincipalId::from("u_carol")],
                    reactor_profiles: Vec::new(),
                    includes_self: false,
                }],
                deleted: None,
            }),
        ),
    )
    .await
    .expect("duplicate history message");
    assert!(matches!(
        dup,
        InboundV2Outcome::StoredMessage {
            duplicate: true,
            ..
        }
    ));
    let got2 = messages::get(h.env.store(), &message_id)
        .expect("get")
        .expect("row");
    assert_eq!(got2.reactions.len(), 2);

    // 3. Live removal at `now + 200` sets `removed = 1`; older history snapshot (`now`) MUST NOT resurrect it.
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_rx_rem_bob",
            now + 200,
            InboundEvent::ReactionChanged(ReactionChangedEvent {
                target: loc.clone(),
                actor: PrincipalRef::human("u_bob", "Bob"),
                actor_origin: ActorOrigin::Peer,
                emoji: EmojiRef::unicode("👍"),
                op: ReactionOp::Remove,
                reaction_id: None,
            }),
        ),
    )
    .await
    .expect("remove reaction");

    let stale_resync = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_hist_stale",
            now,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: loc.clone(),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("u_bob", "Bob"),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("Shipping check"),
                created_at: TimestampMs::new(now),
                edited_at: None,
                mentions_self: false,
                is_backfill: true,
                reactions: vec![MessageReactionSummary {
                    emoji: EmojiRef::unicode("👍"),
                    count: 2,
                    reactors: vec![PrincipalId::from("u_bob"), PrincipalId::from("u_carol")],
                    reactor_profiles: Vec::new(),
                    includes_self: false,
                }],
                deleted: None,
            }),
        ),
    )
    .await
    .expect("stale history resync");
    assert!(matches!(
        stale_resync,
        InboundV2Outcome::StoredMessage {
            duplicate: true,
            ..
        }
    ));
    let got3 = messages::get(h.env.store(), &message_id)
        .expect("get")
        .expect("row");
    assert_eq!(
        got3.reactions.len(),
        1,
        "stale history snapshot must not resurrect removed reaction"
    );

    // 4. Orphan `upsert_v2_reaction(message_id: None)` at newer timestamp must preserve non-null `message_id`.
    let carol_acc = got3.reactions[0].actor.account_id.clone().unwrap();
    h.env
        .store()
        .write(|w| {
            cm_v2::upsert_v2_reaction(
                w,
                &UpsertReactionV2 {
                    ws: WS,
                    conn: &h.con,
                    space_ext_id: DEFAULT_GROUP_SPACE,
                    message_ext_id: "",
                    message_source_id: "7715418368450235637",
                    message_id: None,
                    actor_account_id: &carol_acc,
                    emoji: &EmojiRef::unicode("👍"),
                    origin: "manual",
                    removed: false,
                    at: now + 500,
                    time_source: "provider",
                    revision: None,
                },
            )
        })
        .expect("coalesce message_id");
    let got4 = messages::get(h.env.store(), &message_id)
        .expect("get")
        .expect("row");
    assert_eq!(got4.reactions.len(), 1);

    // 5. `resolve_locator` resolves `source_id`-only locator via `external_id` fallback on another conn.
    let resolved_other_conn = h
        .env
        .store()
        .read(|r| cm_v2::resolve_locator(r, "con_other", &space_id, &loc))
        .expect("resolve_locator");
    assert_eq!(resolved_other_conn.as_deref(), Some(message_id.as_str()));
}

#[tokio::test(flavor = "multi_thread")]
async fn v2_mixed_locator_reactions_converge_and_resist_clock_skew() {
    use steve_store::channel_message_repo::v2::{self as cm_v2, UpsertReactionV2};

    let h = setup().await;
    let now = h.ch.now();

    let loc_full = |ext: &str, src: &str| MessageLocator {
        space_id: steve_channel_api::RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        source_id: Some(steve_channel_api::MessageSourceId::from(src)),
        platform_id: Some(steve_channel_api::PlatformMessageId::from(ext)),
    };

    // (a) History (`om_mix_1` + `7715418368450999001`) followed by live source-only removal:
    //     both locators must converge onto one row so the live removal deletes the reaction.
    let hist_a = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_mix_a_hist",
            now,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: loc_full("om_mix_1", "7715418368450999001"),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("u_bob", "Bob"),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("Mixed locator msg A"),
                created_at: TimestampMs::new(now),
                edited_at: None,
                mentions_self: false,
                is_backfill: true,
                reactions: vec![MessageReactionSummary {
                    emoji: EmojiRef::unicode("👍"),
                    count: 1,
                    reactors: vec![PrincipalId::from("u_bob")],
                    reactor_profiles: Vec::new(),
                    includes_self: false,
                }],
                deleted: None,
            }),
        ),
    )
    .await
    .expect("hist A");
    let InboundV2Outcome::StoredMessage {
        message_id: mid_a, ..
    } = hist_a
    else {
        panic!("expected StoredMessage");
    };

    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_mix_a_live_rem",
            now + 200,
            InboundEvent::ReactionChanged(ReactionChangedEvent {
                target: MessageLocator::from_source(DEFAULT_GROUP_SPACE, "7715418368450999001"),
                actor: PrincipalRef::human("u_bob", "Bob"),
                actor_origin: ActorOrigin::Peer,
                emoji: EmojiRef::unicode("👍"),
                op: ReactionOp::Remove,
                reaction_id: None,
            }),
        ),
    )
    .await
    .expect("live remove A");

    assert!(
        messages::get(h.env.store(), &mid_a)
            .unwrap()
            .unwrap()
            .reactions
            .is_empty(),
        "source-only remove must tombstoned history om_+source_id reaction"
    );

    // (b) Reverse order: live source-only reaction arrives BEFORE history (`om_mix_2` + `7715...002`).
    let live_b = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_mix_b_msg",
            now,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_source(DEFAULT_GROUP_SPACE, "7715418368450999002"),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("u_bob", "Bob"),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("Mixed locator msg B"),
                created_at: TimestampMs::new(now),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: vec![],
                deleted: None,
            }),
        ),
    )
    .await
    .expect("live B msg");
    let InboundV2Outcome::StoredMessage {
        message_id: mid_b, ..
    } = live_b
    else {
        panic!("expected StoredMessage");
    };
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_mix_b_live_add",
            now + 100,
            InboundEvent::ReactionChanged(ReactionChangedEvent {
                target: MessageLocator::from_source(DEFAULT_GROUP_SPACE, "7715418368450999002"),
                actor: PrincipalRef::human("u_bob", "Bob"),
                actor_origin: ActorOrigin::Peer,
                emoji: EmojiRef::unicode("👌"),
                op: ReactionOp::Add,
                reaction_id: None,
            }),
        ),
    )
    .await
    .expect("live B add");
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_mix_b_hist_dup",
            now,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: loc_full("om_mix_2", "7715418368450999002"),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("u_bob", "Bob"),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("Mixed locator msg B"),
                created_at: TimestampMs::new(now),
                edited_at: None,
                mentions_self: false,
                is_backfill: true,
                reactions: vec![MessageReactionSummary {
                    emoji: EmojiRef::unicode("👌"),
                    count: 1,
                    reactors: vec![PrincipalId::from("u_bob")],
                    reactor_profiles: Vec::new(),
                    includes_self: false,
                }],
                deleted: None,
            }),
        ),
    )
    .await
    .expect("hist B dup");
    let got_b = h
        .env
        .store()
        .read(|r| cm_v2::load_v2_by_ids(r, std::slice::from_ref(&mid_b), -1))
        .expect("load_v2_by_ids b");
    assert_eq!(got_b[&mid_b].reactions.len(), 1);
    assert_eq!(got_b[&mid_b].reactions[0].origin, "manual");
    assert_eq!(got_b[&mid_b].reactions[0].at, now + 100);

    // (c) Clock skew (`occurred_at = created_at - 500`) in BOTH directions:
    //     real live removal beats observed history snapshot baseline without resurrection.
    let hist_c = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_mix_c_hist",
            now,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: loc_full("om_mix_3", "7715418368450999003"),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("u_bob", "Bob"),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("Skew msg C"),
                created_at: TimestampMs::new(now),
                edited_at: None,
                mentions_self: false,
                is_backfill: true,
                reactions: vec![MessageReactionSummary {
                    emoji: EmojiRef::unicode("👌"),
                    count: 1,
                    reactors: vec![PrincipalId::from("u_bob")],
                    reactor_profiles: Vec::new(),
                    includes_self: false,
                }],
                deleted: None,
            }),
        ),
    )
    .await
    .expect("hist C");
    let InboundV2Outcome::StoredMessage {
        message_id: mid_c, ..
    } = hist_c
    else {
        panic!("expected StoredMessage");
    };
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_mix_c_skew_rem",
            now - 500,
            InboundEvent::ReactionChanged(ReactionChangedEvent {
                target: MessageLocator::from_source(DEFAULT_GROUP_SPACE, "7715418368450999003"),
                actor: PrincipalRef::human("u_bob", "Bob"),
                actor_origin: ActorOrigin::Peer,
                emoji: EmojiRef::unicode("👌"),
                op: ReactionOp::Remove,
                reaction_id: None,
            }),
        ),
    )
    .await
    .expect("skew remove C");
    assert!(
        messages::get(h.env.store(), &mid_c)
            .unwrap()
            .unwrap()
            .reactions
            .is_empty(),
        "clock-skewed live removal must supersede history baseline"
    );

    let live_d = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_mix_d_msg",
            now,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: loc_full("om_mix_4", "7715418368450999004"),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("u_bob", "Bob"),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("Skew msg D"),
                created_at: TimestampMs::new(now),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: vec![],
                deleted: None,
            }),
        ),
    )
    .await
    .expect("live D");
    let InboundV2Outcome::StoredMessage {
        message_id: mid_d, ..
    } = live_d
    else {
        panic!("expected StoredMessage");
    };
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_mix_d_skew_rem",
            now - 500,
            InboundEvent::ReactionChanged(ReactionChangedEvent {
                target: MessageLocator::from_source(DEFAULT_GROUP_SPACE, "7715418368450999004"),
                actor: PrincipalRef::human("u_bob", "Bob"),
                actor_origin: ActorOrigin::Peer,
                emoji: EmojiRef::unicode("👌"),
                op: ReactionOp::Remove,
                reaction_id: None,
            }),
        ),
    )
    .await
    .expect("skew remove D");
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_mix_d_stale_hist",
            now,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: loc_full("om_mix_4", "7715418368450999004"),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("u_bob", "Bob"),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("Skew msg D"),
                created_at: TimestampMs::new(now),
                edited_at: None,
                mentions_self: false,
                is_backfill: true,
                reactions: vec![MessageReactionSummary {
                    emoji: EmojiRef::unicode("👌"),
                    count: 1,
                    reactors: vec![PrincipalId::from("u_bob")],
                    reactor_profiles: Vec::new(),
                    includes_self: false,
                }],
                deleted: None,
            }),
        ),
    )
    .await
    .expect("stale hist D");
    assert!(
        messages::get(h.env.store(), &mid_d)
            .unwrap()
            .unwrap()
            .reactions
            .is_empty(),
        "stale history snapshot must not resurrect clock-skewed removal"
    );

    // (d) Direct mixed-locator upsert at equal timestamp must keep manual over unknown.
    let bob_acc = got_b[&mid_b].reactions[0].actor_account_id.clone();
    h.env
        .store()
        .write(|w| {
            cm_v2::upsert_v2_reaction(
                w,
                &UpsertReactionV2 {
                    ws: WS,
                    conn: &h.con,
                    space_ext_id: DEFAULT_GROUP_SPACE,
                    message_ext_id: "om_mix_2",
                    message_source_id: "",
                    message_id: Some(&mid_b),
                    actor_account_id: &bob_acc,
                    emoji: &EmojiRef::unicode("👌"),
                    origin: "unknown",
                    removed: false,
                    at: now + 100,
                    time_source: "provider",
                    revision: None,
                },
            )
        })
        .expect("mixed upsert must preserve manual over unknown");
    let got_b2 = h
        .env
        .store()
        .read(|r| cm_v2::load_v2_by_ids(r, std::slice::from_ref(&mid_b), -1))
        .expect("load_v2_by_ids b2");
    assert_eq!(got_b2[&mid_b].reactions.len(), 1);
    assert_eq!(got_b2[&mid_b].reactions[0].origin, "manual");
}

#[tokio::test(flavor = "multi_thread")]
async fn history_reaction_reactor_profiles_persist_cold_reactor_names() {
    let h = setup().await;
    let now = h.ch.now();
    let loc = MessageLocator {
        space_id: steve_channel_api::RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        platform_id: Some(steve_channel_api::PlatformMessageId::from("om_cold_rx_1")),
        source_id: Some(steve_channel_api::MessageSourceId::from(
            "7715418368450999100",
        )),
    };
    let mut cold_actor = PrincipalRef::human("u_cold_reactor", "Linus");
    cold_actor.avatar_url = Some("https://cdn.example.invalid/linus.png".to_string());

    let out = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_cold_reactor_profile",
            now,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: loc,
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("u_bob", "Bob"),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("Cold reactor snapshot"),
                created_at: TimestampMs::new(now),
                edited_at: None,
                mentions_self: false,
                is_backfill: true,
                reactions: vec![MessageReactionSummary {
                    emoji: EmojiRef::unicode("👍"),
                    count: 1,
                    reactors: vec![PrincipalId::from("u_cold_reactor")],
                    reactor_profiles: vec![cold_actor],
                    includes_self: false,
                }],
                deleted: None,
            }),
        ),
    )
    .await
    .expect("cold reactor history message");
    let InboundV2Outcome::StoredMessage { message_id, .. } = out else {
        panic!("expected StoredMessage");
    };
    let got = messages::get(h.env.store(), &message_id)
        .expect("get message")
        .expect("message exists");
    assert_eq!(got.reactions.len(), 1);
    assert_eq!(got.reactions[0].actor.name, "Linus");

    // Backward compatibility: JSON without `reactor_profiles` still deserializes cleanly.
    let legacy_json = json!({
        "emoji": { "kind": "unicode", "glyph": "👍" },
        "count": 1,
        "reactors": ["u_legacy"],
        "includes_self": false
    });
    let parsed: MessageReactionSummary =
        serde_json::from_value(legacy_json).expect("legacy summary JSON must deserialize");
    assert!(parsed.reactor_profiles.is_empty());
    assert_eq!(parsed.reactors.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn s8_content_updated_preserves_edited_at_skips_unchanged_and_interops_on_wire() {
    use std::time::Duration;
    use steve_channel_api::{ChannelDriver, SubscribeFrom, SubscribeReq};
    use steve_channel_wire::{
        MediaChannel, WireChannelDriver, WireTiming, serve_ndjson_connection,
    };
    use steve_types::{BusEvent, ChannelsEvent, DomainEvent};

    let h = setup().await;
    let now = h.ch.now();
    let count_chan_msg_events = |msg_id: &str| -> usize {
        h.env
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    BusEvent::Domain(DomainEvent::Channels(ChannelsEvent::ChanMessage { id, .. }))
                        if id.as_str() == msg_id
                )
            })
            .count()
    };

    // 1. Ingest initial unedited card message.
    let loc = MessageLocator::both(DEFAULT_GROUP_SPACE, "src_s8_1", "plat_s8_1");
    let InboundV2Outcome::StoredMessage {
        space_id,
        message_id,
        ..
    } = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_s8_create",
            now,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: loc.clone(),
                sender: PrincipalRef::human("u_card", "Card Bot"),
                actor_origin: ActorOrigin::Peer,
                thread_id: None,
                root_locator: None,
                reply_to: None,
                content: MessageContent::plain("Card v1"),
                created_at: TimestampMs::new(now),
                edited_at: None,
                deleted: None,
                reactions: vec![],
                mentions_self: false,
                is_backfill: false,
            }),
        ),
    )
    .await
    .expect("create s8 message")
    else {
        panic!("expected StoredMessage");
    };
    let created_row = messages::get(h.env.store(), &message_id)
        .unwrap()
        .expect("created row");
    assert_eq!(created_row.edited_at, None);

    // 2. Non-edit content refresh updates text/content_v2 and emits ChanMessage, without touching edited_at.
    let card_v2 = MessageContent::from_blocks(
        vec![ContentBlock::Card {
            card: SemanticCard {
                header: Some(CardHeader {
                    title: "Build Progress".to_owned(),
                    subtitle: Some("Running".to_owned()),
                    tone: CardTone::Info,
                }),
                body: vec![ContentBlock::Paragraph {
                    inlines: vec![steve_channel_api::InlineNode::text("Card v2 chunk")],
                }],
                fields: Vec::new(),
                actions: Vec::new(),
                footer: None,
            },
        }],
        Default::default(),
    );
    let emits_before_v2 = count_chan_msg_events(&message_id);
    let out_v2 = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_s8_refresh_v2",
            now + 100,
            InboundEvent::MessageContentUpdated(MessageContentUpdatedEvent {
                target: loc.clone(),
                updated_at: TimestampMs::new(now + 100),
                revision: Some(2),
                actor: Some(PrincipalRef::human("u_card", "Card Bot")),
                actor_origin: ActorOrigin::Peer,
                new_content: card_v2.clone(),
            }),
        ),
    )
    .await
    .expect("content updated v2");
    assert_eq!(
        out_v2,
        InboundV2Outcome::ContentUpdated {
            space_id: space_id.clone(),
            message_id: message_id.clone(),
        }
    );
    let row_after_v2 = messages::get(h.env.store(), &message_id)
        .unwrap()
        .expect("after v2");
    assert_eq!(
        row_after_v2.edited_at, None,
        "non-edit refresh must not set edited_at"
    );
    assert_eq!(
        row_after_v2.text.as_deref(),
        Some(card_v2.plain_fallback.as_str())
    );
    assert_eq!(row_after_v2.content_v2.as_ref(), Some(&card_v2));
    assert_eq!(count_chan_msg_events(&message_id), emits_before_v2 + 1);

    // 3. Identical content MUST complete via read-only hash check without acquiring `store.write`
    //    and MUST emit 0 new `ChanMessage` (SSE) events. Hold the writer lock on another thread.
    struct ReleaseOnDrop(Option<std::sync::mpsc::Sender<()>>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let store_holder = h.env.store().clone();
    let write_holder = std::thread::spawn(move || {
        store_holder
            .write(|_w| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();
    });
    let _release_guard = ReleaseOnDrop(Some(release_tx));
    tokio::time::timeout(Duration::from_secs(3), entered_rx)
        .await
        .expect("writer barrier entered")
        .expect("writer signal");

    let emits_before_dup = count_chan_msg_events(&message_id);
    let out_dup = tokio::time::timeout(
        Duration::from_secs(2),
        inbound_v2::handle_envelope(
            &h.ch,
            WS,
            &h.bound,
            envelope(
                "ev_s8_refresh_dup",
                now + 200,
                InboundEvent::MessageContentUpdated(MessageContentUpdatedEvent {
                    target: loc.clone(),
                    updated_at: TimestampMs::new(now + 200),
                    revision: Some(3),
                    actor: None,
                    actor_origin: ActorOrigin::Peer,
                    new_content: card_v2.clone(),
                }),
            ),
        ),
    )
    .await
    .expect("unchanged content_updated must not block on store.write lock")
    .expect("unchanged content_updated ok");
    assert_eq!(
        out_dup,
        InboundV2Outcome::ContentUnchanged {
            space_id: space_id.clone(),
            message_id: message_id.clone(),
        }
    );
    assert_eq!(count_chan_msg_events(&message_id), emits_before_dup);
    drop(_release_guard);
    write_holder.join().unwrap();

    // 4. Genuine `MessageEdited` sets `edited_at`.
    let real_edit_at = now + 500;
    let out_edit = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_s8_real_edit",
            real_edit_at,
            InboundEvent::MessageEdited(MessageEditedEvent {
                target: loc.clone(),
                edited_at: TimestampMs::new(real_edit_at),
                revision: Some(4),
                editor: Some(PrincipalRef::human("u_card", "Card Bot")),
                actor_origin: ActorOrigin::Peer,
                new_content: MessageContent::plain("Manual user edit"),
            }),
        ),
    )
    .await
    .expect("real edit");
    assert_eq!(
        out_edit,
        InboundV2Outcome::Edited {
            space_id: space_id.clone(),
            message_id: message_id.clone(),
        }
    );
    let row_after_edit = messages::get(h.env.store(), &message_id)
        .unwrap()
        .expect("after real edit");
    assert_eq!(row_after_edit.edited_at, Some(real_edit_at));

    // 5. Subsequent `MessageContentUpdated` updates text & emits ChanMessage, preserving `edited_at`.
    let emits_before_post_edit = count_chan_msg_events(&message_id);
    let post_edit_content = MessageContent::plain("Post-edit streaming refresh");
    let out_post = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_s8_post_edit_refresh",
            now + 900,
            InboundEvent::MessageContentUpdated(MessageContentUpdatedEvent {
                target: loc.clone(),
                updated_at: TimestampMs::new(now + 900),
                revision: Some(5),
                actor: None,
                actor_origin: ActorOrigin::Peer,
                new_content: post_edit_content.clone(),
            }),
        ),
    )
    .await
    .expect("post-edit content updated");
    assert_eq!(
        out_post,
        InboundV2Outcome::ContentUpdated {
            space_id: space_id.clone(),
            message_id: message_id.clone(),
        }
    );
    let row_after_post = messages::get(h.env.store(), &message_id)
        .unwrap()
        .expect("after post-edit refresh");
    assert_eq!(
        row_after_post.text.as_deref(),
        Some("Post-edit streaming refresh")
    );
    assert_eq!(
        row_after_post.edited_at,
        Some(real_edit_at),
        "content refresh after genuine edit must preserve original edited_at"
    );
    assert_eq!(
        count_chan_msg_events(&message_id),
        emits_before_post_edit + 1
    );

    // 6. Purged message ignores `MessageContentUpdated` without rewriting or emitting SSE.
    steve_store::testkit::channels::seed::messages::mark_message_purged(h.env.store(), &message_id)
        .expect("mark purged");
    let emits_before_purged = count_chan_msg_events(&message_id);
    let out_purged = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_s8_purged",
            now + 1100,
            InboundEvent::MessageContentUpdated(MessageContentUpdatedEvent {
                target: loc.clone(),
                updated_at: TimestampMs::new(now + 1100),
                revision: Some(6),
                actor: None,
                actor_origin: ActorOrigin::Peer,
                new_content: MessageContent::plain("Should not resurrect"),
            }),
        ),
    )
    .await
    .expect("purged content update");
    assert_eq!(
        out_purged,
        InboundV2Outcome::Ignored("content_update_target_not_found")
    );
    assert_eq!(count_chan_msg_events(&message_id), emits_before_purged);

    // 7. End-to-end wire test through `serve_ndjson_connection` + `WireChannelDriver` -> `handle_envelope`.
    let fake_v2 = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let (hub_io, plugin_io) = tokio::io::duplex(64 * 1024);
    let srv_task = tokio::spawn(serve_ndjson_connection(
        plugin_io,
        fake_v2.clone(),
        steve_channel_api::MAX_FRAME_BYTES_CEILING,
        Duration::from_secs(5),
    ));
    let wire_driver = Arc::new(
        WireChannelDriver::connect_ndjson_stream(
            hub_io,
            MediaChannel::Disabled,
            WireTiming::default(),
        )
        .await
        .expect("wire driver connect"),
    );
    let (_, mut wire_rx) = wire_driver
        .subscribe(SubscribeReq {
            from: SubscribeFrom::Now,
        })
        .await
        .expect("wire subscribe");
    let wire_loc = MessageLocator::both(DEFAULT_GROUP_SPACE, "src_s8_wire", "plat_s8_wire");
    let wire_msg_res = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        envelope(
            "ev_s8_wire_seed",
            now + 1200,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: wire_loc.clone(),
                sender: PrincipalRef::human("u_wire", "Wire Card"),
                actor_origin: ActorOrigin::Peer,
                thread_id: None,
                root_locator: None,
                reply_to: None,
                content: MessageContent::plain("Wire card v1"),
                created_at: TimestampMs::new(now + 1200),
                edited_at: None,
                deleted: None,
                reactions: vec![],
                mentions_self: false,
                is_backfill: false,
            }),
        ),
    )
    .await
    .expect("seed wire msg");
    let InboundV2Outcome::StoredMessage {
        message_id: wire_mid,
        ..
    } = wire_msg_res
    else {
        panic!("expected StoredMessage");
    };

    fake_v2.inject_event(InboundEvent::MessageContentUpdated(
        MessageContentUpdatedEvent {
            target: wire_loc.clone(),
            updated_at: TimestampMs::new(now + 1300),
            revision: Some(2),
            actor: None,
            actor_origin: ActorOrigin::Peer,
            new_content: MessageContent::plain("Wire card v2 via RPC"),
        },
    ));
    fake_v2.inject_event(InboundEvent::MessageEdited(MessageEditedEvent {
        target: wire_loc.clone(),
        edited_at: TimestampMs::new(now + 1400),
        revision: Some(3),
        editor: None,
        actor_origin: ActorOrigin::Peer,
        new_content: MessageContent::plain("Wire card real edit"),
    }));

    let b1 = tokio::time::timeout(Duration::from_secs(3), wire_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let out_wire_cu = inbound_v2::handle_envelope(&h.ch, WS, &h.bound, b1.events[0].clone())
        .await
        .unwrap();
    assert!(matches!(
        out_wire_cu,
        InboundV2Outcome::ContentUpdated { .. }
    ));
    assert_eq!(
        messages::get(h.env.store(), &wire_mid)
            .unwrap()
            .unwrap()
            .edited_at,
        None
    );

    let b2 = tokio::time::timeout(Duration::from_secs(3), wire_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let out_wire_ed = inbound_v2::handle_envelope(&h.ch, WS, &h.bound, b2.events[0].clone())
        .await
        .unwrap();
    assert!(matches!(out_wire_ed, InboundV2Outcome::Edited { .. }));
    assert_eq!(
        messages::get(h.env.store(), &wire_mid)
            .unwrap()
            .unwrap()
            .edited_at,
        Some(now + 1400)
    );

    drop(wire_rx);
    wire_driver.close();
    drop(wire_driver);
    let _ = srv_task.await;
}
