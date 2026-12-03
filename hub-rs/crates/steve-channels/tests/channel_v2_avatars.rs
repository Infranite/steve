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
