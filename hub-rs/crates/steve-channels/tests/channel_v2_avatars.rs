//! End-to-end Hub tests for Step 7 group & DM avatars (`channel.v2`):
//! - Strict proxy-only policy: Hub persists ONLY validated opaque `avatar_asset_id` values and
//!   NEVER persists or forwards arbitrary external `avatar_url` values (blocks third-party IP
//!   leaks, internal DNS names, and non-standard ports without maintaining a brittle blocklist).
//! - Partial `SpaceMetadata` updates omitting `avatar_asset_id` preserve stored `avatar_asset_id`.
//! - `GET /spaces` and `conversations::list` emit same-origin `/api/spaces/:id/avatar` plus
//!   `self_chat` and `counterpart` across groups and DMs.
//! - `GET /spaces/:id/avatar` proxies raster bytes through `DriverRegistry` (`media.download`),
//!   enforcing workspace isolation, `Cache-Control: private, no-store`, fail-closed raster
//!   sniffing (blocking SVG/HTML), and typed error statuses (`404`, `502`, `503`).

#[path = "support/digest_env.rs"]
mod digest_env;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use digest_env::TestEnv;
use serde_json::{Value, json};
use steve_channel_api::{
    AssetId, ChannelDriver, ExternalBoundary, RemoteSpaceId, SpaceKind as V2SpaceKind,
    SpaceMetadata,
};
use steve_channels::avatars::sync_space_v2_metadata;
use steve_channels::fake::channel::FakeChannel;
use steve_channels::fake::v2::{CapabilityProfile, FakeChannelDriver};
use steve_channels::{Channels, SpaceKind, api, conversations};
use steve_flow::testkit::FakeCore;
use steve_flow::{FlowSetup, LinearExecutor};
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::testkit::{ME, OTHER, WS, WS2, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_store::{Contacts, StoreError};
use tempfile::TempDir;
use tower::ServiceExt;

/// Minimal valid 1x1 PNG file header + IHDR bytes for raster sniffing tests.
const SAMPLE_PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90wS\xde";

struct H {
    env: TestEnv,
    _keys: TempDir,
    fake: Arc<FakeChannel>,
    ch: Channels,
    api: Router,
    con: String,
    driver: FakeChannelDriver,
}

async fn setup() -> H {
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
        .adapter(fake.clone())
        .build();
    let api = api::routes(ch.clone()).with_state(env.modules.clone());
    let (con, _bot_acc) =
        FakeChannel::seed_connection(env.store(), &caller(WS, ME), None).expect("connection");
    let driver = FakeChannelDriver::new(CapabilityProfile::FullBot);
    let hello = driver.hello().await.expect("driver hello");
    ch.drivers()
        .register(con.clone(), Arc::new(driver.clone()), hello);
    H {
        env,
        _keys: keys,
        fake,
        ch,
        api,
        con,
        driver,
    }
}

async fn seed_space_via_inbound(
    h: &H,
    kind: SpaceKind,
    external: &str,
    name: &str,
    sender_handle: &str,
    sender_name: &str,
) -> (String, Option<String>) {
    h.fake
        .space(external, name, kind, false, &[(sender_handle, sender_name)]);
    let inbound =
        h.ch.on_inbound(
            WS,
            &h.con,
            FakeChannel::message(external, &format!("msg_{external}"), sender_handle, "hello"),
        )
        .await
        .expect("inbound");
    let party_id = h
        .env
        .store()
        .read(|r| {
            let space = steve_store::channel_spaces::rows::get(r, &inbound.space_id)?
                .expect("space exists");
            Ok::<_, StoreError>(
                steve_channels::spaces::dm_party(r, &space)
                    .expect("dm_party")
                    .0
                    .and_then(|c| c.party_id),
            )
        })
        .expect("read party");
    (inbound.space_id, party_id)
}

async fn http_get(api: &Router, uri: &str, ws: &str, user: &str) -> axum::response::Response {
    let mut req = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::HOST, "hub.test:8440")
        .body(Body::empty())
        .expect("request");
    req.extensions_mut().insert(caller(ws, user));
    api.clone().oneshot(req).await.expect("oneshot")
}

#[tokio::test(flavor = "multi_thread")]
async fn group_and_dm_avatars_persist_expose_and_proxy_safely() {
    let h = setup().await;
    let now = h.ch.now();

    let (url_only_space, _) = seed_space_via_inbound(
        &h,
        SpaceKind::Group,
        "oc_group_url_only",
        "外部链接群",
        "ou_bob",
        "张伟",
    )
    .await;
    let (proxied_space, _) = seed_space_via_inbound(
        &h,
        SpaceKind::Group,
        "oc_group_proxy",
        "工程群",
        "ou_bob",
        "张伟",
    )
    .await;
    let (no_avatar_space, _) = seed_space_via_inbound(
        &h,
        SpaceKind::Group,
        "oc_group_none",
        "临时群",
        "ou_bob",
        "张伟",
    )
    .await;
    let (dm_space, alice_party_opt) =
        seed_space_via_inbound(&h, SpaceKind::Dm, "oc_dm_alice", "", "ou_alice", "王小丽").await;
    let alice_party = alice_party_opt.expect("DM counterpart party");

    // Seed an uploaded file + seed on Alice's party.
    h.env
        .store()
        .write(|w| {
            Contacts::new(w).set_avatar(&alice_party, &json!({"seed": 7, "file": "f_custom_1"}))?;
            Ok::<_, StoreError>(())
        })
        .expect("update alice avatar");

    // Persist channel.v2 metadata.
    h.env
        .store()
        .write(|w| {
            // Untrusted/external avatar_url WITHOUT avatar_asset_id MUST NOT be persisted or exposed.
            sync_space_v2_metadata(
                w,
                WS,
                &url_only_space,
                &SpaceMetadata {
                    space_id: RemoteSpaceId::new("oc_group_url_only"),
                    kind: V2SpaceKind::Group,
                    name: "外部链接群".into(),
                    topic: None,
                    avatar_url: Some("https://evil.example/pixel.png".into()),
                    avatar_asset_id: None,
                    member_count: Some(5),
                    human_member_count: Some(4),
                    bot_member_count: Some(1),
                    external_boundary: ExternalBoundary::InternalOnly,
                    shared_space_key: None,
                    archived: false,
                    native_url: None,
                },
                true,
                None,
                now,
            )
            .expect("sync url-only");

            // Group with proxied avatar_asset_id (even if an external avatar_url is also present).
            sync_space_v2_metadata(
                w,
                WS,
                &proxied_space,
                &SpaceMetadata {
                    space_id: RemoteSpaceId::new("oc_group_proxy"),
                    kind: V2SpaceKind::Group,
                    name: "工程群".into(),
                    topic: None,
                    avatar_url: Some("https://metadata.google.internal/computeMetadata/v1".into()),
                    avatar_asset_id: Some(AssetId::new("a.c.oc_group_proxy.YWJj")),
                    member_count: Some(8),
                    human_member_count: Some(7),
                    bot_member_count: Some(1),
                    external_boundary: ExternalBoundary::Unknown,
                    shared_space_key: None,
                    archived: false,
                    native_url: None,
                },
                false,
                None,
                now,
            )
            .expect("sync proxied");

            // Partial update omitting avatar_asset_id preserves stored avatar_asset_id.
            sync_space_v2_metadata(
                w,
                WS,
                &proxied_space,
                &SpaceMetadata {
                    space_id: RemoteSpaceId::new("oc_group_proxy"),
                    kind: V2SpaceKind::Group,
                    name: "工程群".into(),
                    topic: None,
                    avatar_url: None,
                    avatar_asset_id: None,
                    member_count: Some(9),
                    human_member_count: Some(8),
                    bot_member_count: Some(1),
                    external_boundary: ExternalBoundary::InternalOnly,
                    shared_space_key: None,
                    archived: false,
                    native_url: None,
                },
                true,
                None,
                now + 1,
            )
            .expect("sync partial");

            // DM with proxied peer avatar_asset_id (`a.c.<dm>.<peer_key>`).
            sync_space_v2_metadata(
                w,
                WS,
                &dm_space,
                &SpaceMetadata {
                    space_id: RemoteSpaceId::new("oc_dm_alice"),
                    kind: V2SpaceKind::Direct,
                    name: "王小丽".into(),
                    topic: None,
                    avatar_url: Some(
                        "https://s1-imfile.feishucdn.com/static-resource/v1/v3_alice~".into(),
                    ),
                    avatar_asset_id: Some(AssetId::new("a.c.oc_dm_alice.djNfYWxpY2U")),
                    member_count: Some(2),
                    human_member_count: Some(1),
                    bot_member_count: Some(1),
                    external_boundary: ExternalBoundary::InternalOnly,
                    shared_space_key: None,
                    archived: false,
                    native_url: None,
                },
                true,
                None,
                now,
            )
            .expect("sync dm");
            Ok::<_, StoreError>(())
        })
        .expect("write v2 space metadata");

    // Verify raw external avatar_url is never stored as an asset id.
    h.env
        .store()
        .read(|r| {
            let url_only_meta =
                steve_store::channel_spaces::v2::get_meta(r, &url_only_space)?.expect("meta");
            assert!(
                url_only_meta.avatar_asset_id.is_none(),
                "Hub must never store raw external avatar_url as avatar_asset_id"
            );
            Ok::<_, StoreError>(())
        })
        .expect("verify db meta");

    // 2. Verify GET /spaces exposes ONLY same-origin proxy URLs.
    let res = http_get(&h.api, "/spaces", WS, ME).await;
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .expect("spaces body");
    let spaces_json: Vec<Value> = serde_json::from_slice(&body).expect("spaces json");
    let find_space = |id: &str| {
        spaces_json
            .iter()
            .find(|s| s["id"].as_str() == Some(id))
            .expect("space in list")
    };
    assert!(find_space(&url_only_space)["avatar_url"].is_null());
    assert_eq!(
        find_space(&proxied_space)["avatar_url"].as_str(),
        Some(format!("/api/spaces/{proxied_space}/avatar").as_str())
    );
    assert_eq!(
        find_space(&dm_space)["avatar_url"].as_str(),
        Some(format!("/api/spaces/{dm_space}/avatar").as_str())
    );
    assert!(find_space(&no_avatar_space)["avatar_url"].is_null());

    // 3. Verify conversations::list emits same-origin proxy avatar_url, self_chat, and counterpart.
    let viewer = h.ch.modules().viewer(&caller(WS, ME)).expect("viewer");
    let convs = conversations::list(h.env.store(), WS, &viewer).expect("conversations list");
    let find_conv = |id: &str| {
        convs
            .iter()
            .find(|c| c["space_id"].as_str() == Some(id))
            .expect("conversation in list")
    };
    assert!(find_conv(&url_only_space)["avatar_url"].is_null());
    assert_eq!(
        find_conv(&proxied_space)["avatar_url"].as_str(),
        Some(format!("/api/spaces/{proxied_space}/avatar").as_str())
    );
    let dm_conv = find_conv(&dm_space);
    assert_eq!(dm_conv["dm"], json!(true));
    assert_eq!(dm_conv["self_chat"], json!(false));
    assert_eq!(dm_conv["counterpart"]["name"], json!("王小丽"));
    assert_eq!(
        dm_conv["counterpart"]["avatar"]["file"],
        json!("f_custom_1")
    );
    assert_eq!(
        dm_conv["avatar_url"].as_str(),
        Some(format!("/api/spaces/{dm_space}/avatar").as_str())
    );

    // 4. Verify GET /spaces/{id}/avatar proxies valid raster PNG with private, no-store & nosniff.
    h.driver.seed_media(
        "a.c.oc_group_proxy.YWJj",
        "application/octet-stream",
        SAMPLE_PNG.to_vec(),
    );
    let res = http_get(&h.api, &format!("/spaces/{proxied_space}/avatar"), WS, ME).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    assert_eq!(
        res.headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        res.headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok()),
        Some("default-src 'none'; sandbox")
    );
    assert_eq!(
        res.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, max-age=300")
    );
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .expect("png bytes");
    assert_eq!(bytes.as_ref(), SAMPLE_PNG);

    // 5. Fail-closed on SVG/HTML payload even if upstream claims image/svg+xml (using a fresh
    //    uncached asset id so the bounded LRU avatar cache from step 4 is bypassed).
    h.env
        .store()
        .write(|w| {
            steve_store::channel_spaces::v2::update_presentation_meta(
                w,
                WS,
                &proxied_space,
                Some("a.c.oc_group_proxy.c3Zn"),
                None,
                now + 5,
            )
        })
        .expect("update proxied_space to fresh svg asset id");
    h.driver.seed_media(
        "a.c.oc_group_proxy.c3Zn",
        "image/svg+xml",
        b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>".to_vec(),
    );
    let res = http_get(&h.api, &format!("/spaces/{proxied_space}/avatar"), WS, ME).await;
    assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
    let err_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .expect("err body"),
    )
    .expect("err json");
    assert_eq!(err_json["reason"], json!("invalid_image"));

    // 6. 404 when space has no avatar_asset_id or when requested from another workspace.
    let res = http_get(&h.api, &format!("/spaces/{no_avatar_space}/avatar"), WS, ME).await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let res = http_get(
        &h.api,
        &format!("/spaces/{proxied_space}/avatar"),
        WS2,
        OTHER,
    )
    .await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    // 7. 503 disconnected when driver is unregistered.
    h.ch.drivers().unregister(&h.con);
    let res = http_get(&h.api, &format!("/spaces/{proxied_space}/avatar"), WS, ME).await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    let disc_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .expect("disc body"),
    )
    .expect("disc json");
    assert_eq!(disc_json["reason"], json!("disconnected"));
}

struct V2AvatarHarness {
    env: TestEnv,
    _keys: TempDir,
    ch: Channels,
    api: Router,
    con: String,
    driver: Arc<FakeChannelDriver>,
    bound: Arc<steve_channels::drivers::BoundDriver>,
}

async fn setup_v2_avatar_harness() -> V2AvatarHarness {
    use steve_channels::adapters::ext_ws;
    use steve_channels::v2_session;

    let core = Arc::new(FakeCore::default());
    let flow_setup = FlowSetup::new(core);
    let env = TestEnv::new(|r| {
        flow_setup.register(r);
        connections::register(r);
    });
    env.store()
        .write(|w| {
            steve_modules::accounts::service::ensure_seeds(w, WS)?;
            steve_store::Systems(w).upsert_declared(
                ext_ws::SYSTEM,
                ext_ws::SYSTEM_LABEL,
                "ext_ws",
                steve_store::now(),
            )?;
            let owner = steve_modules::contacts::service::ensure_base(w, &caller(WS, ME))?;
            let owner_acc = steve_store::Accounts(w).insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: ext_ws::SYSTEM.into(),
                    family: ext_ws::SYSTEM.into(),
                    party_id: owner.id.clone(),
                    kind: "personal".into(),
                    handle: "fake-realm-1:id:u_owner_1".into(),
                    handle_display: "fake-realm-1:id:u_owner_1".into(),
                    display_name: "Owner".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "test".into(),
                    source_label: "test".into(),
                },
            )?;
            steve_store::Connections(w).insert(&steve_store::ConnRow {
                id: "con_v2_ava".into(),
                workspace_id: WS.into(),
                account_id: owner_acc.id,
                adapter: ext_ws::ADAPTER.into(),
                auth: "credential".into(),
                granted_scopes: vec![],
                caps: vec![],
                disabled_caps: vec![],
                credential_item: None,
                status: "ok".into(),
                health: steve_store::HealthState::default(),
                config: json!({
                    "platform": "feishu",
                    "realm": "fake-realm-1",
                    "identity": "self",
                }),
                last_sync: Some(1),
                created_by: ME.into(),
                revision: 1,
                created: 1,
                updated: 1,
            })?;
            Ok::<_, steve_modules::ApiError>(())
        })
        .expect("seed v2 harness");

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
    let api = api::routes(ch.clone()).with_state(env.modules.clone());
    let driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    driver.set_platform_code("feishu");
    let bound = v2_session::register_v2_driver(
        &ch,
        WS,
        "con_v2_ava",
        driver.clone(),
        std::time::Duration::from_secs(5),
    )
    .await
    .expect("register v2 driver");

    V2AvatarHarness {
        env,
        _keys: keys,
        ch,
        api,
        con: "con_v2_ava".into(),
        driver,
        bound,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sender_and_participant_avatars_persist_and_proxy_across_v2_paths() {
    use steve_channel_api::{
        ActorOrigin, EmojiRef, EventId, InboundEnvelope, InboundEvent, MemberRole,
        MembershipChangeKind, MembershipEvent, MessageContent, MessageCreatedEvent, MessageLocator,
        PrincipalKind, PrincipalRef, ReactionChangedEvent, ReactionOp, SpaceMember,
        SystemNoticeEvent, SystemNoticeKind, TimestampMs,
    };
    use steve_channels::fake::v2::DEFAULT_GROUP_SPACE;
    use steve_channels::inbound_v2;
    use steve_types::{BusEvent, DomainEvent, PeopleEvent};

    let h = setup_v2_avatar_harness().await;
    let now = h.ch.now();
    let env_wrap = |id: &str, ts: i64, payload: InboundEvent| InboundEnvelope {
        event_id: EventId::new(id),
        cursor: None,
        occurred_at: TimestampMs::new(ts),
        time_precision_ms: 1,
        received_at: TimestampMs::new(ts),
        payload,
    };

    let mut alice = PrincipalRef::human("u_sender_alice", "Alice");
    alice.avatar_url = Some("https://evil.example/alice.png".into());
    alice.avatar_asset_id = Some(AssetId::new("a.u.alice.v1"));

    // 1. Fresh MessageCreated persists sender avatar_asset_id, ignores raw URL, and proxies PNG bytes.
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        env_wrap(
            "ev_sender_fresh",
            now,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_source(DEFAULT_GROUP_SPACE, "src_ava_1"),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: alice.clone(),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("hi with avatar"),
                created_at: TimestampMs::new(now),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: Vec::new(),
                deleted: None,
            }),
        ),
    )
    .await
    .expect("fresh sender msg");

    let party_id_for_handle = |raw_handle: &str| -> String {
        h.env
            .store()
            .read(|r| {
                let acc_id = steve_store::Accounts(r)
                    .by_handle(WS, steve_channels::adapters::ext_ws::SYSTEM, raw_handle)?
                    .expect("account");
                let acc = steve_store::Accounts(r).get(&acc_id)?.expect("acc row");
                Ok::<_, StoreError>(acc.party_id)
            })
            .expect("read party id")
    };
    let alice_party = party_id_for_handle("fake-realm-1:id:u_sender_alice");
    h.driver
        .seed_media("a.u.alice.v1", "image/png", SAMPLE_PNG.to_vec());
    let res = http_get(&h.api, &format!("/parties/{alice_party}/avatar"), WS, ME).await;
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .expect("alice png");
    assert_eq!(bytes.as_ref(), SAMPLE_PNG);
    h.env
        .store()
        .read(|r| {
            let p = r.contacts().party(&alice_party)?.unwrap();
            assert_eq!(
                p.avatar["url"],
                json!(format!("/api/parties/{alice_party}/avatar"))
            );
            assert_eq!(p.avatar["asset_id"], json!("a.u.alice.v1"));
            assert_eq!(p.avatar["connection_id"], json!(h.con));
            Ok::<_, StoreError>(())
        })
        .expect("check v1 asset");

    // 2. Duplicate MessageCreated with updated avatar_asset_id updates party & emits party_changed.
    let _ = h.env.take_events();
    let mut alice_v2 = alice.clone();
    alice_v2.avatar_asset_id = Some(AssetId::new("a.u.alice.v2"));
    let dup = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        env_wrap(
            "ev_sender_dup_resync",
            now + 1_000,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_source(DEFAULT_GROUP_SPACE, "src_ava_1"),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: alice_v2,
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("hi with avatar"),
                created_at: TimestampMs::new(now),
                edited_at: None,
                mentions_self: false,
                is_backfill: true,
                reactions: Vec::new(),
                deleted: None,
            }),
        ),
    )
    .await
    .expect("dup sender msg");
    assert!(matches!(
        dup,
        inbound_v2::InboundV2Outcome::StoredMessage {
            duplicate: true,
            ..
        }
    ));
    let events_dup = h.env.take_events();
    assert!(events_dup.iter().any(|ev| matches!(
        ev,
        BusEvent::Domain(DomainEvent::People(PeopleEvent::Party { id, ws }))
            if id.as_str() == alice_party && ws.as_str() == WS
    )));
    h.env
        .store()
        .read(|r| {
            let p = r.contacts().party(&alice_party)?.unwrap();
            assert_eq!(p.avatar["asset_id"], json!("a.u.alice.v2"));
            Ok::<_, StoreError>(())
        })
        .expect("check v2 asset");

    // 3. Bot sender persists avatar and serves via proxy.
    let mut bot_sender = PrincipalRef::bot("u_grp_bot", "AlertBot");
    bot_sender.avatar_asset_id = Some(AssetId::new("a.u.bot.v1"));
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        env_wrap(
            "ev_sender_bot",
            now + 2_000,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_source(DEFAULT_GROUP_SPACE, "src_ava_bot"),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: bot_sender,
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("alert"),
                created_at: TimestampMs::new(now + 2_000),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: Vec::new(),
                deleted: None,
            }),
        ),
    )
    .await
    .expect("bot msg");
    let bot_party = party_id_for_handle("fake-realm-1:id:u_grp_bot");
    h.driver
        .seed_media("a.u.bot.v1", "image/png", SAMPLE_PNG.to_vec());
    let bot_res = http_get(&h.api, &format!("/parties/{bot_party}/avatar"), WS, ME).await;
    assert_eq!(bot_res.status(), StatusCode::OK);

    // 4. ReactionChanged persists actor avatar.
    let mut carol = PrincipalRef::human("u_rx_carol", "Carol");
    carol.avatar_asset_id = Some(AssetId::new("a.u.carol.v1"));
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        env_wrap(
            "ev_rx_carol",
            now + 3_000,
            InboundEvent::ReactionChanged(ReactionChangedEvent {
                target: MessageLocator::from_source(DEFAULT_GROUP_SPACE, "src_ava_1"),
                actor: carol,
                actor_origin: ActorOrigin::Peer,
                emoji: EmojiRef::unicode("👍"),
                op: ReactionOp::Add,
                reaction_id: None,
            }),
        ),
    )
    .await
    .expect("reaction carol");
    let carol_party = party_id_for_handle("fake-realm-1:id:u_rx_carol");
    h.env
        .store()
        .read(|r| {
            assert_eq!(
                r.contacts().party(&carol_party)?.unwrap().avatar["asset_id"],
                json!("a.u.carol.v1")
            );
            Ok::<_, StoreError>(())
        })
        .expect("check carol asset");

    // 5. MembershipAdded (and repeated Added for existing member) + RoleChanged persist member avatars.
    let mut dave = PrincipalRef::human("u_mem_dave", "Dave");
    dave.avatar_asset_id = Some(AssetId::new("a.u.dave.v1"));
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        env_wrap(
            "ev_mem_add_dave",
            now + 4_000,
            InboundEvent::MembershipChanged(MembershipEvent {
                space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                change: MembershipChangeKind::Added,
                members: vec![SpaceMember {
                    principal: dave.clone(),
                    role: MemberRole::Member,
                    joined_at: None,
                }],
                member_count: None,
                external_boundary: None,
            }),
        ),
    )
    .await
    .expect("member added");
    let dave_party = party_id_for_handle("fake-realm-1:id:u_mem_dave");
    h.env
        .store()
        .read(|r| {
            assert_eq!(
                r.contacts().party(&dave_party)?.unwrap().avatar["asset_id"],
                json!("a.u.dave.v1")
            );
            Ok::<_, StoreError>(())
        })
        .expect("check dave v1");

    dave.avatar_asset_id = Some(AssetId::new("a.u.dave.v1b"));
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        env_wrap(
            "ev_mem_readd_dave",
            now + 4_500,
            InboundEvent::MembershipChanged(MembershipEvent {
                space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                change: MembershipChangeKind::Added,
                members: vec![SpaceMember {
                    principal: dave.clone(),
                    role: MemberRole::Member,
                    joined_at: None,
                }],
                member_count: None,
                external_boundary: None,
            }),
        ),
    )
    .await
    .expect("member re-added");
    h.env
        .store()
        .read(|r| {
            assert_eq!(
                r.contacts().party(&dave_party)?.unwrap().avatar["asset_id"],
                json!("a.u.dave.v1b")
            );
            Ok::<_, StoreError>(())
        })
        .expect("check dave re-added v1b");

    dave.avatar_asset_id = Some(AssetId::new("a.u.dave.v2"));
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        env_wrap(
            "ev_mem_role_dave",
            now + 5_000,
            InboundEvent::MembershipChanged(MembershipEvent {
                space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                change: MembershipChangeKind::RoleChanged,
                members: vec![SpaceMember {
                    principal: dave,
                    role: MemberRole::Admin,
                    joined_at: None,
                }],
                member_count: None,
                external_boundary: None,
            }),
        ),
    )
    .await
    .expect("member role changed");
    h.env
        .store()
        .read(|r| {
            assert_eq!(
                r.contacts().party(&dave_party)?.unwrap().avatar["asset_id"],
                json!("a.u.dave.v2")
            );
            Ok::<_, StoreError>(())
        })
        .expect("check dave v2");

    // 6. `sync_space_members_v2` (list_members -> reconcile_v2_member_snapshot) persists member avatars.
    let mut eve = PrincipalRef::human("u_sync_eve", "Eve");
    eve.avatar_asset_id = Some(AssetId::new("a.u.eve.v1"));
    h.driver.upsert_space(
        SpaceMetadata {
            space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
            kind: V2SpaceKind::Group,
            name: "Engineering".into(),
            topic: None,
            avatar_url: None,
            avatar_asset_id: None,
            member_count: Some(1),
            human_member_count: Some(1),
            bot_member_count: Some(0),
            external_boundary: ExternalBoundary::InternalOnly,
            shared_space_key: None,
            archived: false,
            native_url: None,
        },
        vec![SpaceMember {
            principal: eve,
            role: MemberRole::Member,
            joined_at: None,
        }],
        true,
    );
    let synced =
        h.ch.sync_space_members_v2(WS, &h.con, DEFAULT_GROUP_SPACE)
            .await
            .expect("sync_space_members_v2");
    assert!(synced);
    let eve_party = party_id_for_handle("fake-realm-1:id:u_sync_eve");
    h.env
        .store()
        .read(|r| {
            assert_eq!(
                r.contacts().party(&eve_party)?.unwrap().avatar["asset_id"],
                json!("a.u.eve.v1")
            );
            Ok::<_, StoreError>(())
        })
        .expect("check eve synced asset");

    // 7. SystemNotice updates real actor's avatar, while PrincipalKind::System ("0") is ignored.
    let mut erin = PrincipalRef::human("u_notice_erin", "Erin");
    erin.avatar_asset_id = Some(AssetId::new("a.u.erin.v1"));
    let mut sys0 = PrincipalRef::human("0", "System");
    sys0.kind = PrincipalKind::System;
    sys0.avatar_asset_id = Some(AssetId::new("a.u.sys0.ignored"));

    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        env_wrap(
            "ev_sys_erin",
            now + 6_000,
            InboundEvent::SystemNotice(SystemNoticeEvent {
                space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                thread_id: None,
                notice_kind: SystemNoticeKind::MemberJoined,
                content: MessageContent::plain("Erin joined"),
                actor: Some(erin),
            }),
        ),
    )
    .await
    .expect("sys notice erin");
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        env_wrap(
            "ev_sys_0",
            now + 7_000,
            InboundEvent::SystemNotice(SystemNoticeEvent {
                space_id: RemoteSpaceId::new(DEFAULT_GROUP_SPACE),
                thread_id: None,
                notice_kind: SystemNoticeKind::Other,
                content: MessageContent::plain("System notice"),
                actor: Some(sys0),
            }),
        ),
    )
    .await
    .expect("sys notice 0");
    let erin_party = party_id_for_handle("fake-realm-1:id:u_notice_erin");
    h.env
        .store()
        .read(|r| {
            assert_eq!(
                r.contacts().party(&erin_party)?.unwrap().avatar["asset_id"],
                json!("a.u.erin.v1")
            );
            assert!(
                steve_store::Accounts(r)
                    .by_handle(
                        WS,
                        steve_channels::adapters::ext_ws::SYSTEM,
                        "fake-realm-1:id:0"
                    )?
                    .is_none()
            );
            Ok::<_, StoreError>(())
        })
        .expect("check erin and sys0");
}

#[tokio::test(flavor = "multi_thread")]
async fn group_avatar_backfill_persists_on_inbound_backfill_and_on_demand_open() {
    use steve_channel_api::{
        ActorOrigin, EventId, InboundEnvelope, InboundEvent, MessageContent, MessageCreatedEvent,
        MessageLocator, PrincipalRef, TimestampMs,
    };
    use steve_channels::adapters::ext_ws;
    use steve_channels::history_sync::{SpaceBackfillStatus, SpaceSyncOutcome};
    use steve_channels::inbound_v2;
    use steve_channels::spaces::{self, NewSpace};
    use steve_store::channel_positions;
    use steve_store::channel_spaces::v2 as space_v2;
    use steve_types::{BusEvent, ChannelsEvent, DomainEvent};

    let h = setup_v2_avatar_harness().await;
    let now = h.ch.now();
    let viewer = h.ch.modules().viewer(&caller(WS, ME)).expect("viewer");

    let env_msg =
        |id: &str, space_ext: &str, msg_src: &str, ts: i64, is_backfill: bool| InboundEnvelope {
            event_id: EventId::new(id),
            cursor: None,
            occurred_at: TimestampMs::new(ts),
            time_precision_ms: 1,
            received_at: TimestampMs::new(ts),
            payload: InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_source(space_ext, msg_src),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human("u_grp_peer", "Peer"),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("ping"),
                created_at: TimestampMs::new(ts),
                edited_at: None,
                mentions_self: false,
                is_backfill,
                reactions: Vec::new(),
                deleted: None,
            }),
        };

    let seed_space = |kind: SpaceKind, ext: &str, name: &str| -> String {
        h.env
            .store()
            .write(|w| {
                let (sp, created) = spaces::locate_or_create(
                    w,
                    &NewSpace {
                        ws: WS,
                        system_id: ext_ws::SYSTEM,
                        connection_id: &h.con,
                        kind,
                        external_id: ext,
                        name,
                        member_count: 3,
                        bot_count: Some(0),
                        has_external: false,
                        membership_verified_conn: Some(&h.con),
                        muted: false,
                        now,
                        platform: Some("feishu"),
                    },
                )?;
                assert!(created);
                space_v2::update_meta(
                    w,
                    WS,
                    &sp.id,
                    &space_v2::SpaceV2MetaUpdate {
                        avatar_asset_id: None,
                        native_url: None,
                        external_boundary: ExternalBoundary::InternalOnly,
                        members_complete: true,
                        member_count: Some(3),
                        human_member_count: Some(3),
                        bot_member_count: Some(0),
                        verified_conn: Some(&h.con),
                    },
                    now,
                )?;
                Ok::<_, steve_modules::ApiError>(sp.id)
            })
            .expect("seed space")
    };

    let upsert_space_meta = |ext: &str, kind: V2SpaceKind, name: &str, asset: Option<&str>| {
        h.driver.upsert_space(
            SpaceMetadata {
                space_id: RemoteSpaceId::new(ext),
                kind,
                name: name.into(),
                topic: None,
                avatar_url: Some("https://evil.example/avatar.png".into()),
                avatar_asset_id: asset.map(AssetId::new),
                member_count: Some(3),
                human_member_count: Some(3),
                bot_member_count: Some(0),
                external_boundary: ExternalBoundary::InternalOnly,
                shared_space_key: None,
                archived: false,
                native_url: None,
            },
            Vec::new(),
            false,
        );
    };

    // 1. Named existing group with NULL avatar triggers get_space, persists avatar_asset_id, and
    //    preserves its existing name without overwriting.
    let named_sp = seed_space(SpaceKind::Group, "oc_named_missing", "已命名老群");
    upsert_space_meta(
        "oc_named_missing",
        V2SpaceKind::Group,
        "上游返回的不同名",
        Some("a.c.oc_named_missing.v1"),
    );
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        env_msg("ev_named_miss", "oc_named_missing", "src_nm_1", now, false),
    )
    .await
    .expect("named missing avatar msg");

    h.driver
        .seed_media("a.c.oc_named_missing.v1", "image/png", SAMPLE_PNG.to_vec());
    h.env
        .store()
        .read(|r| {
            let sp = steve_store::channel_spaces::rows::get(r, &named_sp)?.unwrap();
            assert_eq!(sp.name, "已命名老群");
            let meta = space_v2::get_meta(r, &named_sp)?.unwrap();
            assert_eq!(
                meta.avatar_asset_id.as_deref(),
                Some("a.c.oc_named_missing.v1")
            );
            Ok::<_, StoreError>(())
        })
        .expect("check named missing backfill");
    let res = http_get(&h.api, &format!("/spaces/{named_sp}/avatar"), WS, ME).await;
    assert_eq!(res.status(), StatusCode::OK);

    // 2. Named avatarless group enters cooldown after 1 get_space; immediate retry skips get_space.
    let cd_sp = seed_space(SpaceKind::Group, "oc_avatarless_cd", "无头像群");
    upsert_space_meta("oc_avatarless_cd", V2SpaceKind::Group, "无头像群", None);
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        env_msg("ev_cd_1", "oc_avatarless_cd", "src_cd_1", now + 100, false),
    )
    .await
    .expect("cd msg 1");
    upsert_space_meta(
        "oc_avatarless_cd",
        V2SpaceKind::Group,
        "无头像群",
        Some("a.c.oc_avatarless_cd.late"),
    );
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        env_msg("ev_cd_2", "oc_avatarless_cd", "src_cd_2", now + 200, false),
    )
    .await
    .expect("cd msg 2");
    h.env
        .store()
        .read(|r| {
            let meta = space_v2::get_meta(r, &cd_sp)?.unwrap();
            assert!(
                meta.avatar_asset_id.is_none(),
                "cooldown must skip get_space for avatarless group on immediate retry"
            );
            Ok::<_, StoreError>(())
        })
        .expect("check cd no refetch");

    // 3. Brand-new group created on is_backfill=true (member sync skipped) still persists avatar.
    upsert_space_meta(
        "oc_new_bf",
        V2SpaceKind::Group,
        "历史新群",
        Some("a.c.oc_new_bf.v1"),
    );
    let out_bf = inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        env_msg("ev_new_bf", "oc_new_bf", "src_bf_1", now + 300, true),
    )
    .await
    .expect("new backfill msg");
    let inbound_v2::InboundV2Outcome::StoredMessage {
        space_id: new_bf_sp,
        ..
    } = out_bf
    else {
        panic!("expected StoredMessage");
    };
    h.driver
        .seed_media("a.c.oc_new_bf.v1", "image/png", SAMPLE_PNG.to_vec());
    h.env
        .store()
        .read(|r| {
            let meta = space_v2::get_meta(r, &new_bf_sp)?.unwrap();
            assert_eq!(meta.avatar_asset_id.as_deref(), Some("a.c.oc_new_bf.v1"));
            Ok::<_, StoreError>(())
        })
        .expect("check new bf group avatar");
    let res_bf = http_get(&h.api, &format!("/spaces/{new_bf_sp}/avatar"), WS, ME).await;
    assert_eq!(res_bf.status(), StatusCode::OK);

    // 4a. Stale on-demand open with 0 messages backfills missing group avatar synchronously.
    let stale_sp = seed_space(SpaceKind::Group, "oc_stale_open", "陈旧待打开群");
    upsert_space_meta(
        "oc_stale_open",
        V2SpaceKind::Group,
        "陈旧待打开群",
        Some("a.c.oc_stale_open.v1"),
    );
    h.driver
        .seed_media("a.c.oc_stale_open.v1", "image/png", SAMPLE_PNG.to_vec());
    let sync_stale = h.ch.sync_space_if_stale(&viewer, &stale_sp).await;
    assert_eq!(
        sync_stale,
        SpaceSyncOutcome::Synced {
            recovered: 0,
            duplicates: 0,
            status: SpaceBackfillStatus::Ok,
        }
    );
    h.env
        .store()
        .read(|r| {
            assert_eq!(
                space_v2::get_meta(r, &stale_sp)?
                    .unwrap()
                    .avatar_asset_id
                    .as_deref(),
                Some("a.c.oc_stale_open.v1")
            );
            Ok::<_, StoreError>(())
        })
        .expect("check stale on_demand avatar");
    assert_eq!(
        http_get(&h.api, &format!("/spaces/{stale_sp}/avatar"), WS, ME)
            .await
            .status(),
        StatusCode::OK
    );

    // 4b. Already-fresh on-demand open returns Fresh immediately & backfills avatar in background.
    let fresh_sp = seed_space(SpaceKind::Group, "oc_fresh_open", "已同步但缺头像群");
    h.env
        .store()
        .write(|w| channel_positions::save_space_reconciled_at(w, WS, &h.con, &fresh_sp, now, now))
        .expect("mark fresh");
    let _ = h.env.take_events();
    upsert_space_meta(
        "oc_fresh_open",
        V2SpaceKind::Group,
        "已同步但缺头像群",
        Some("a.c.oc_fresh_open.v1"),
    );
    h.driver
        .seed_media("a.c.oc_fresh_open.v1", "image/png", SAMPLE_PNG.to_vec());
    assert_eq!(
        h.ch.sync_space_if_stale(&viewer, &fresh_sp).await,
        SpaceSyncOutcome::Fresh
    );
    steve_runtime::testkit::eventually("fresh open background avatar backfill", || async {
        h.env
            .store()
            .read(|r| {
                Ok::<_, StoreError>(
                    space_v2::get_meta(r, &fresh_sp)?
                        .and_then(|m| m.avatar_asset_id)
                        .as_deref()
                        == Some("a.c.oc_fresh_open.v1"),
                )
            })
            .unwrap_or(false)
    })
    .await;
    let fresh_events = h.env.take_events();
    assert!(fresh_events.iter().any(|ev| matches!(
        ev,
        BusEvent::Domain(DomainEvent::Channels(ChannelsEvent::Space { id, ws }))
            if id.as_str() == fresh_sp && ws.as_str() == WS
    )));
    assert_eq!(
        http_get(&h.api, &format!("/spaces/{fresh_sp}/avatar"), WS, ME)
            .await
            .status(),
        StatusCode::OK
    );

    // 4c. DM space without avatar_asset_id must NOT trigger get_space on inbound or on_demand open.
    let dm_sp = seed_space(SpaceKind::Dm, "dm_no_ava", "李四");
    upsert_space_meta(
        "dm_no_ava",
        V2SpaceKind::Direct,
        "李四",
        Some("a.c.dm.should_not_backfill"),
    );
    inbound_v2::handle_envelope(
        &h.ch,
        WS,
        &h.bound,
        env_msg("ev_dm_no_ava", "dm_no_ava", "src_dm_1", now + 400, false),
    )
    .await
    .expect("dm inbound");
    let _ = h.ch.sync_space_if_stale(&viewer, &dm_sp).await;
    h.env
        .store()
        .read(|r| {
            let meta = space_v2::get_meta(r, &dm_sp)?.unwrap();
            assert!(
                meta.avatar_asset_id.is_none(),
                "DM space without avatar must never trigger group get_space backfill"
            );
            Ok::<_, StoreError>(())
        })
        .expect("check dm no backfill");
}
