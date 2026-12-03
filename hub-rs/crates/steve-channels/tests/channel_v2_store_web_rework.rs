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
    CardTone, ChannelDriver, ContentBlock, EmojiRef, EventId, InboundEnvelope, InboundEvent,
    MediaKind, MessageContent, MessageCreatedEvent, MessageLocator, PrincipalRef,
    ReactionChangedEvent, ReactionOp, SemanticCard, TimestampMs,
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
    let hello = driver.hello().await.expect("driver hello");
    ch.drivers().register(con.clone(), driver, hello);
    let bound = ch.drivers().get(&con).expect("bound driver");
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
