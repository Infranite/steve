//! Contract & wire integration tests for `steve-channel-api`, `steve-channel-wire`, and
//! `steve-channel-conformance` against [`FakeChannelDriver`].
//!
//! Covers:
//! - Certified conformance across all 5 capability profiles, read-only policy, source-only IDs,
//!   and Bot no-echo mode.
//! - Certification vs smoke distinction (`is_certified()` refuses `HarnessNotProvided` skips).
//! - Negative conformance checks (dishonest edit & non-orthogonal thread/reply targets fail).
//! - Wire transport: duplex NDJSON, real `UnixStream::pair()` + `SMV2`, Axum HTTP `/v2/media`
//!   (auth, SHA-256 header, size caps), pinned-TLS `WsEndpoint::build_http_client`, concurrent
//!   non-HOL server RPC dispatch, periodic `ping` keepalive & NDJSON silence timeout, fail-closed
//!   session termination on backpressure overflow or malformed inbound batches, live
//!   `CapabilitiesChanged` update on `WireChannelDriver::hello()`, and `ChannelError` →
//!   `steve_types::Error` conversion.

#[path = "support/v2_harness.rs"]
mod v2_harness;

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use steve_channel_api::{
    AccountMode, ActorOrigin, AssetId, AuthState, CapabilityGapReason, CapabilityKey,
    CapabilityState, ChannelDriver, ChannelError, ChannelErrorCode, ChannelHello, ChannelLimits,
    ContentBlock, ContentFidelity, ContentProvenance, ErrorDetail, ErrorScope, HistoryOrder,
    HistoryReq, IdempotencyKey, InboundEnvelope, InboundEvent, InlineNode, MAX_FRAME_BYTES_CEILING,
    MediaDownloadReq, MediaKind, MediaUploadReq, MediaUploadRes, MemberListReq, MessageContent,
    MessageCreatedEvent, MessageLocator, PrincipalRef, ProfileDecl, RemoteSpaceId, RetryDirective,
    SubscribeFrom, SubscribeReq, TenantInfo, TextStyleFlags, ThreadId, TimestampMs, WritePolicy,
};
use steve_channel_conformance::{
    CaseVerdict, ConformanceConfig, ConformanceSuite, SkipReason, SuiteGroup,
};
use steve_channel_wire::codec::{
    self, EmptyParams, HelloParams, IncomingFrame, METHOD_CHANGES_BATCH, METHOD_HELLO, METHOD_PING,
    PingRes, WireFrameError,
};
#[cfg(unix)]
use steve_channel_wire::serve_unix_connection;
use steve_channel_wire::{
    DEFAULT_TEST_WS_TOKEN, EndpointRefusal, MediaChannel, WireChannelDriver, WireTiming,
    WsChannelServer, WsEndpoint, connect_duplex_wire, is_valid_bearer_token,
    serve_demux_connection, serve_ndjson_connection, smv2_download_on_stream,
    smv2_upload_on_stream,
};
use steve_channels::fake::v2::{
    CapabilityProfile, DEFAULT_GROUP_SPACE, FakeChannelDriver, MISSING_DIRECTORY_SCOPE,
    MISSING_MEMBERS_SCOPE, full_bot_capabilities,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tower::ServiceExt;
use v2_harness::FakeDriverHarness;

#[tokio::test]
async fn all_five_capability_profiles_pass_certified_conformance_suite() {
    let profiles = [
        CapabilityProfile::FullBot,
        CapabilityProfile::DelegatedUser,
        CapabilityProfile::NoThreadNoEdit,
        CapabilityProfile::DegradedScope,
        CapabilityProfile::MinimalTextOnly,
    ];

    for profile in profiles {
        let cfg = ConformanceConfig::default();
        let driver = FakeChannelDriver::new(profile);
        let harness = FakeDriverHarness::new(driver.clone(), cfg.peer.clone());
        let report = ConformanceSuite::run(&driver, Some(&harness), &cfg).await;
        report.assert_certified();
        assert_eq!(report.protocol_version, 2);
        assert_eq!(report.account_mode, profile.account_mode());
        for group in SuiteGroup::ALL {
            assert!(
                !report.cases_in(group).is_empty(),
                "profile {profile:?} missing cases for group {}",
                group.code()
            );
        }

        match profile {
            CapabilityProfile::FullBot => {
                // Only `read_state` is ModeUnsupported for Bot; all other groups (incl. TDirectory) run fully.
                assert_eq!(report.harness_skipped_count(), 0);
                assert!(
                    report
                        .cases_in(SuiteGroup::TDirectory)
                        .iter()
                        .all(|c| c.verdict == CaseVerdict::Passed),
                    "enterprise FullBot must pass all TDirectory cases"
                );
            }
            CapabilityProfile::DelegatedUser => {
                assert!(
                    report
                        .cases_in(SuiteGroup::TInteractive)
                        .iter()
                        .all(|c| matches!(
                            c.verdict,
                            CaseVerdict::Skipped {
                                reason: SkipReason::CapabilityUnavailable(
                                    CapabilityGapReason::ModeUnsupported
                                )
                            }
                        )),
                    "delegated user must skip interactivity with ModeUnsupported"
                );
                assert!(
                    report
                        .cases_in(SuiteGroup::TDirectory)
                        .iter()
                        .all(|c| c.verdict == CaseVerdict::Passed),
                    "enterprise DelegatedUser must pass all TDirectory cases"
                );
            }
            CapabilityProfile::DegradedScope => {
                assert!(
                    report
                        .cases_in(SuiteGroup::TInteractive)
                        .iter()
                        .all(|c| matches!(
                            c.verdict,
                            CaseVerdict::Skipped {
                                reason: SkipReason::CapabilityUnavailable(
                                    CapabilityGapReason::ModeUnsupported
                                )
                            }
                        )),
                    "degraded delegated user must skip interactivity with ModeUnsupported"
                );
                assert!(
                    report
                        .cases_in(SuiteGroup::TDirectory)
                        .iter()
                        .any(|c| matches!(
                            &c.verdict,
                            CaseVerdict::Skipped {
                                reason: SkipReason::CapabilityUnavailable(
                                    CapabilityGapReason::MissingPermission { scope_code }
                                )
                            } if scope_code == MISSING_DIRECTORY_SCOPE
                        )),
                    "degraded scope must report MissingPermission on TDirectory"
                );
            }
            CapabilityProfile::NoThreadNoEdit => {
                assert!(report.cases_in(SuiteGroup::TThreadReply).iter().any(|c| {
                    c.name == "unavailable_threads_rejects_honestly"
                        && c.verdict == CaseVerdict::Passed
                }));
            }
            CapabilityProfile::MinimalTextOnly => {
                assert!(
                    report
                        .cases_in(SuiteGroup::TRichCardMedia)
                        .iter()
                        .any(|c| matches!(c.verdict, CaseVerdict::Skipped { .. })),
                    "minimal text-only profile must skip unavailable media upload/download"
                );
                assert!(
                    report
                        .cases_in(SuiteGroup::TDirectory)
                        .iter()
                        .any(|c| c.name == "tenant_classification_and_account_key"
                            && c.verdict == CaseVerdict::Passed),
                    "personal minimal profile must pass tenant classification check"
                );
                assert!(
                    report
                        .cases_in(SuiteGroup::TDirectory)
                        .iter()
                        .any(|c| matches!(
                            c.verdict,
                            CaseVerdict::Skipped {
                                reason: SkipReason::CapabilityUnavailable(
                                    CapabilityGapReason::PlatformUnsupported
                                )
                            }
                        )),
                    "personal minimal profile must skip directory RPCs with PlatformUnsupported"
                );
            }
        }
    }
}

#[tokio::test]
async fn no_harness_run_is_smoke_only_and_cannot_certify() {
    let cfg = ConformanceConfig::default();
    let driver = FakeChannelDriver::new(CapabilityProfile::FullBot);
    let report = ConformanceSuite::run(&driver, None, &cfg).await;
    report.assert_smoke_passed();
    assert!(
        !report.is_certified(),
        "conformance without harness MUST NOT certify a plugin"
    );
    assert!(
        report.harness_skipped_count() > 0,
        "expected HarnessNotProvided skips when harness is absent"
    );
}

#[tokio::test]
async fn read_only_write_policy_passes_certified_conformance() {
    let cfg = ConformanceConfig::default();
    let driver = FakeChannelDriver::new(CapabilityProfile::DelegatedUser);
    driver.set_write_policy(WritePolicy::Forbidden);
    let harness = FakeDriverHarness::new(driver.clone(), cfg.peer.clone());

    let report = ConformanceSuite::run(&driver, Some(&harness), &cfg).await;
    report.assert_certified();
    assert_eq!(report.write_policy, WritePolicy::Forbidden);
    assert!(
        report
            .cases_in(SuiteGroup::G2IdempotencyIdentity)
            .iter()
            .any(|c| c.name == "write_policy_forbidden_rejects_writes"
                && c.verdict == CaseVerdict::Passed)
    );
    assert!(report.cases.iter().any(|c| matches!(
        c.verdict,
        CaseVerdict::Skipped {
            reason: SkipReason::WritePolicyRestricted(WritePolicy::Forbidden)
        }
    )));
}

#[tokio::test]
async fn source_only_driver_and_no_echo_bot_pass_certified_conformance() {
    let cfg1 = ConformanceConfig::default();
    let delegated = FakeChannelDriver::new(CapabilityProfile::DelegatedUser);
    delegated.set_source_only_ids(true);
    let h1 = FakeDriverHarness::new(delegated.clone(), cfg1.peer.clone());
    ConformanceSuite::run(&delegated, Some(&h1), &cfg1)
        .await
        .assert_certified();
    assert!(
        delegated
            .sent_messages()
            .iter()
            .all(|(_, r)| r.locator.source_id.is_some() && r.locator.platform_id.is_none())
    );

    // Real bot platforms (e.g. Feishu) often do NOT echo a bot's own outbound messages back on the
    // inbound stream. Certification MUST accept no-echo bots while still catching SelfManual errors.
    let cfg2 = ConformanceConfig::default();
    let bot = FakeChannelDriver::new(CapabilityProfile::FullBot);
    bot.set_emit_outbound_echoes(false);
    let h2 = FakeDriverHarness::new(bot.clone(), cfg2.peer.clone());
    ConformanceSuite::run(&bot, Some(&h2), &cfg2)
        .await
        .assert_certified();
}

#[tokio::test]
async fn runtime_capability_degradation_updates_wire_hello_and_enforces_scope_gap() {
    let fake = FakeChannelDriver::new(CapabilityProfile::DelegatedUser);
    let wire = connect_duplex_wire(Arc::new(fake.clone()), WireTiming::default())
        .await
        .expect("connect duplex wire");
    let (_sub, mut rx) = wire
        .subscribe(SubscribeReq {
            from: SubscribeFrom::Now,
        })
        .await
        .expect("subscribe");

    let members = wire
        .list_members(MemberListReq {
            space_id: RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
            page_token: None,
            limit: Some(50),
        })
        .await
        .expect("initial list_members");
    assert!(members.complete);
    assert_eq!(members.members.len(), 2);

    // Revoke scope at runtime -> wire session receives CapabilitiesChanged AND updates hello().
    let mut degraded = full_bot_capabilities();
    degraded.audience = CapabilityState::unavailable(CapabilityGapReason::MissingPermission {
        scope_code: MISSING_MEMBERS_SCOPE.to_owned(),
    });
    fake.update_capabilities(degraded);

    let batch = rx.recv().await.expect("capabilities changed batch");
    assert!(batch.events.iter().any(|env| {
        matches!(
            &env.payload,
            InboundEvent::CapabilitiesChanged(caps)
                if matches!(
                    caps.gap_reason(CapabilityKey::Audience),
                    Some(CapabilityGapReason::MissingPermission { scope_code })
                        if scope_code == MISSING_MEMBERS_SCOPE
                )
        )
    }));

    // Cached wire hello MUST now reflect the degraded audience capability without reconnecting.
    let live_hello = wire.hello().await.expect("live wire hello");
    assert!(!live_hello.capabilities.audience.is_usable());

    let err = wire
        .list_members(MemberListReq {
            space_id: RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
            page_token: None,
            limit: Some(50),
        })
        .await
        .expect_err("list_members must reject after scope degradation");
    assert_eq!(err.code, ChannelErrorCode::CapabilityUnsupported);
}

#[test]
fn v2_contract_wire_json_round_trips_cleanly_without_untyped_values() {
    let now = TimestampMs::now_utc();
    let hello = ChannelHello {
        protocol_version: 2,
        plugin_id: "example-im".into(),
        plugin_version: "1.0.0".to_owned(),
        platform_code: "example".into(),
        profiles: vec![ProfileDecl {
            id: "channel.v2".to_owned(),
            spec_version: 1,
            capabilities: vec!["im.core".to_owned()],
        }],
        account_mode: AccountMode::Bot,
        realm: "acme-1".into(),
        tenant: TenantInfo::enterprise("acme-1", "Acme Corp"),
        self_org_profile: None,
        self_principal: PrincipalRef::bot("bot_1", "Steve"),
        auth_state: AuthState::Ready,
        write_policy: WritePolicy::Allowed,
        time_precision_ms: 1,
        time_ms: now,
        limits: ChannelLimits::default(),
        capabilities: full_bot_capabilities(),
    };
    hello.validate_at(now).expect("valid hello");
    let json = serde_json::to_string(&hello).expect("serialize hello");
    let decoded: ChannelHello = serde_json::from_str(&json).expect("deserialize hello");
    assert_eq!(decoded, hello);

    let content = MessageContent::from_blocks(
        vec![
            ContentBlock::Paragraph {
                inlines: vec![
                    InlineNode::styled(
                        TextStyleFlags::NONE.strike().italic(),
                        vec![InlineNode::text("old")],
                    ),
                    InlineNode::text(" new"),
                ],
            },
            ContentBlock::Footer {
                inlines: vec![InlineNode::text("Steve")],
            },
        ],
        ContentProvenance {
            fidelity: ContentFidelity::Full,
            native_url: Some("https://example.invalid/m/1".to_owned()),
            platform_type: Some("post".to_owned()),
        },
    );
    let env = InboundEnvelope {
        event_id: "ev_1".into(),
        cursor: Some("seq:1".into()),
        occurred_at: now,
        time_precision_ms: 1,
        received_at: now,
        payload: InboundEvent::MessageCreated(MessageCreatedEvent {
            locator: MessageLocator::both("sp_1", "src_1", "pm_1"),
            thread_id: Some(ThreadId::from("th_1")),
            root_locator: None,
            reply_to: Some(MessageLocator::from_source("sp_1", "src_0")),
            sender: PrincipalRef::human("u_1", "Ada"),
            actor_origin: ActorOrigin::SelfViaPlugin {
                idempotency_key: Some(IdempotencyKey::from("idem_1")),
            },
            content,
            created_at: now,
            edited_at: None,
            mentions_self: false,
            is_backfill: false,
            reactions: Vec::new(),
            deleted: None,
        }),
    };
    let env_json = serde_json::to_string(&env).expect("serialize envelope");
    let env_decoded: InboundEnvelope =
        serde_json::from_str(&env_json).expect("deserialize envelope");
    assert_eq!(env_decoded, env);
}

#[tokio::test]
async fn conformance_suite_catches_dishonest_edit_and_non_orthogonal_targets() {
    let cfg = ConformanceConfig::default();
    let fake = FakeChannelDriver::new(CapabilityProfile::FullBot);
    fake.set_drop_reply_in_thread(true);
    fake.set_dishonest_edit(true);
    let harness = FakeDriverHarness::new(fake.clone(), cfg.peer.clone());

    let report = ConformanceSuite::run(&fake, Some(&harness), &cfg).await;
    assert!(!report.is_certified(), "dishonest driver must fail");
    let failed_names: Vec<&str> = report.failures().into_iter().map(|c| c.name).collect();
    assert!(
        failed_names.contains(&"orthogonal_start_thread_and_quote_child_inside_existing_thread"),
        "expected orthogonality failure, got {failed_names:?}"
    );
    assert!(
        failed_names.contains(&"outbound_edit_follows_capability"),
        "expected dishonest edit failure, got {failed_names:?}"
    );
}

#[tokio::test]
async fn duplex_ndjson_wire_passes_certified_conformance_across_representative_profiles() {
    for profile in [
        CapabilityProfile::FullBot,
        CapabilityProfile::DelegatedUser,
        CapabilityProfile::MinimalTextOnly,
    ] {
        let cfg = ConformanceConfig::default();
        let fake = FakeChannelDriver::new(profile);
        let harness = FakeDriverHarness::new(fake.clone(), cfg.peer.clone());
        let wire = connect_duplex_wire(Arc::new(fake), WireTiming::default())
            .await
            .expect("connect duplex wire");
        let report = ConformanceSuite::run(&wire, Some(&harness), &cfg).await;
        report.assert_certified();
        for group in SuiteGroup::ALL {
            assert!(
                !report.cases_in(group).is_empty(),
                "duplex wire profile {profile:?} missing cases in {}",
                group.code()
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socketpair_demux_serves_ndjson_conformance_and_smv2_binary_media() {
    let cfg = ConformanceConfig::default();
    let fake = FakeChannelDriver::new(CapabilityProfile::FullBot);
    let driver: Arc<dyn ChannelDriver> = Arc::new(fake.clone());
    let hello = fake.hello().await.expect("hello");

    let (client_ctrl, server_ctrl) = tokio::net::UnixStream::pair().expect("unix socketpair");
    let drv_ctrl = driver.clone();
    tokio::spawn(async move {
        serve_unix_connection(
            server_ctrl,
            drv_ctrl,
            MAX_FRAME_BYTES_CEILING,
            Duration::from_secs(5),
        )
        .await;
    });
    let wire = WireChannelDriver::connect_ndjson_stream(
        client_ctrl,
        MediaChannel::InProcess(driver.clone()),
        WireTiming::default(),
    )
    .await
    .expect("handshake over UnixStream::pair");
    let harness = FakeDriverHarness::new(fake.clone(), cfg.peer.clone());
    ConformanceSuite::run(&wire, Some(&harness), &cfg)
        .await
        .assert_certified();

    // SMV2 binary upload + download + SHA-256 verification over real `UnixStream::pair()`.
    let payload_bytes = b"channel-v2-smv2-binary-media-bytes-\x00\xff".to_vec();
    let (client_up, server_up) = tokio::net::UnixStream::pair().expect("unix socketpair");
    let drv_up = driver.clone();
    tokio::spawn(async move {
        serve_unix_connection(
            server_up,
            drv_up,
            MAX_FRAME_BYTES_CEILING,
            Duration::from_secs(5),
        )
        .await;
    });
    let uploaded = smv2_upload_on_stream(
        client_up,
        MediaUploadReq {
            expected_sender: hello.self_principal.id.clone(),
            expected_mode: hello.account_mode,
            kind: MediaKind::Image,
            name: Some("smv2.png".to_owned()),
            mime: "image/png".to_owned(),
            bytes: payload_bytes.clone(),
        },
    )
    .await
    .expect("smv2 upload");
    assert_eq!(uploaded.size_bytes, payload_bytes.len() as u64);

    let (client_dl, server_dl) = tokio::net::UnixStream::pair().expect("unix socketpair");
    let drv_dl = driver.clone();
    tokio::spawn(async move {
        serve_unix_connection(
            server_dl,
            drv_dl,
            MAX_FRAME_BYTES_CEILING,
            Duration::from_secs(5),
        )
        .await;
    });
    let downloaded = smv2_download_on_stream(
        client_dl,
        MediaDownloadReq {
            locator: MessageLocator::from_source(cfg.space_id.clone(), "src_smv2"),
            asset_id: uploaded.asset_id.clone(),
            max_bytes: 1024,
        },
    )
    .await
    .expect("smv2 download");
    assert_eq!(downloaded.bytes, payload_bytes);
    assert_eq!(downloaded.sha256_hex, uploaded.sha256_hex);

    // Oversize rejection (`ContentTooLarge`).
    let (client_big, server_big) = tokio::net::UnixStream::pair().expect("unix socketpair");
    tokio::spawn(async move {
        serve_demux_connection(
            server_big,
            driver,
            MAX_FRAME_BYTES_CEILING,
            Duration::from_secs(5),
        )
        .await;
    });
    let err = smv2_download_on_stream(
        client_big,
        MediaDownloadReq {
            locator: MessageLocator::from_source(cfg.space_id.clone(), "src_smv2"),
            asset_id: uploaded.asset_id,
            max_bytes: 4,
        },
    )
    .await
    .expect_err("oversized smv2 download must fail");
    assert_eq!(err.code, ChannelErrorCode::ContentTooLarge);
}

#[tokio::test]
async fn http_media_router_enforces_bearer_auth_upload_download_sha256_and_size_caps() {
    let fake = FakeChannelDriver::new(CapabilityProfile::FullBot);
    let hello = fake.hello().await.expect("hello");
    let router = WsChannelServer::router(DEFAULT_TEST_WS_TOKEN, Arc::new(fake));

    // 1. Missing / wrong bearer token is rejected with 401.
    let unauth = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v2/media")
                .header("authorization", "Bearer wrong-token-0123456789")
                .header("content-type", "image/png")
                .body(Body::from(b"abc".to_vec()))
                .expect("req"),
        )
        .await
        .expect("oneshot");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 2. Authorized upload returns 200 + `MediaUploadRes`.
    let raw = b"http-v2-media-bytes-payload".to_vec();
    let up_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v2/media")
                .header("authorization", format!("Bearer {DEFAULT_TEST_WS_TOKEN}"))
                .header("content-type", "image/png")
                .header("x-media-kind", "image")
                .header("x-expected-sender", hello.self_principal.id.as_str())
                .header("x-expected-mode", "bot")
                .header("x-media-name", "diagram.png")
                .body(Body::from(raw.clone()))
                .expect("req"),
        )
        .await
        .expect("oneshot");
    assert_eq!(up_resp.status(), StatusCode::OK);
    let up_body = axum::body::to_bytes(up_resp.into_body(), 1024 * 1024)
        .await
        .expect("body");
    let uploaded: MediaUploadRes = serde_json::from_slice(&up_body).expect("MediaUploadRes");
    assert_eq!(uploaded.size_bytes, raw.len() as u64);

    // 3. Authorized download returns 200 + Content-Type + X-Content-Sha256 + exact bytes.
    let dl_uri = format!(
        "/v2/media/{}?space_id={DEFAULT_GROUP_SPACE}&source_id=src_http",
        uploaded.asset_id.as_str()
    );
    let dl_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(&dl_uri)
                .header("authorization", format!("Bearer {DEFAULT_TEST_WS_TOKEN}"))
                .header("x-max-bytes", "1024")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("oneshot");
    assert_eq!(dl_resp.status(), StatusCode::OK);
    assert_eq!(
        dl_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    assert_eq!(
        dl_resp
            .headers()
            .get("x-content-sha256")
            .and_then(|v| v.to_str().ok()),
        Some(uploaded.sha256_hex.as_str())
    );
    let dl_bytes = axum::body::to_bytes(dl_resp.into_body(), 1024 * 1024)
        .await
        .expect("body");
    assert_eq!(dl_bytes.as_ref(), raw.as_slice());

    // 4. Tight X-Max-Bytes returns 413 + structured ChannelError JSON.
    let over_resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(&dl_uri)
                .header("authorization", format!("Bearer {DEFAULT_TEST_WS_TOKEN}"))
                .header("x-max-bytes", "4")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("oneshot");
    assert_eq!(over_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let over_body = axum::body::to_bytes(over_resp.into_body(), 1024 * 1024)
        .await
        .expect("body");
    let over_err: ChannelError = serde_json::from_slice(&over_body).expect("ChannelError");
    assert_eq!(over_err.code, ChannelErrorCode::ContentTooLarge);
}

#[test]
fn wire_endpoint_tls_pin_and_frame_validation_enforces_protocol_rules() {
    let pin = format!("sha256:{}", "a".repeat(64));
    let wss = WsEndpoint::parse("wss://gateway.example.invalid/ws", Some(&pin))
        .expect("valid pinned wss");
    assert_eq!(wss.media_origin(), "https://gateway.example.invalid");
    // Proves pinned rustls ClientConfig from steve-node-wire builds cleanly into reqwest (M2).
    wss.build_http_client(Duration::from_secs(5))
        .expect("pinned TLS HTTP client");

    let ws_loop = WsEndpoint::parse("ws://127.0.0.1:18800/ws", None).expect("loopback ws");
    assert_eq!(ws_loop.media_origin(), "http://127.0.0.1:18800");
    let dl = ws_loop
        .media_download_url(
            &MessageLocator::both("sp_1", "src_1", "pm_1"),
            &AssetId::from("asset:v2{1}"),
        )
        .expect("download url");
    assert_eq!(
        dl.as_str(),
        "http://127.0.0.1:18800/v2/media/asset:v2%7B1%7D?space_id=sp_1&source_id=src_1&platform_id=pm_1"
    );
    for bad in [
        "asset/with space",
        ".",
        "..",
        "../secret",
        "a\\b",
        "a?x=1",
        "a#frag",
        "a%2fb",
    ] {
        let err = ws_loop
            .media_download_url(
                &MessageLocator::both("sp_1", "src_1", "pm_1"),
                &AssetId::from(bad),
            )
            .expect_err("invalid path segment asset_id must be rejected");
        assert_eq!(err.code, ChannelErrorCode::InvalidRequest, "for {bad:?}");
        assert_eq!(
            err.detail,
            ErrorDetail::InvalidField {
                field: "asset_id".into(),
                reason_code: "invalid_path_segment".into(),
            },
            "for {bad:?}"
        );
    }

    assert_eq!(
        WsEndpoint::parse("http://127.0.0.1:18800/ws", None),
        Err(EndpointRefusal::Scheme)
    );
    assert_eq!(
        WsEndpoint::parse("ws://gateway.example.invalid/ws", None),
        Err(EndpointRefusal::PlainNotLoopback)
    );
    assert_eq!(
        WsEndpoint::parse("wss://gateway.example.invalid/ws?token=secret", None),
        Err(EndpointRefusal::Query)
    );
    assert_eq!(
        WsEndpoint::parse("wss://gateway.example.invalid/ws", Some("sha256:nothex")),
        Err(EndpointRefusal::Pin)
    );
    assert!(!is_valid_bearer_token("too-short"));
    assert!(is_valid_bearer_token("0123456789abcdef-valid-token"));

    assert_eq!(
        codec::parse_incoming_frame(
            r#"[{"jsonrpc":"2.0","id":1,"method":"ping","params":{}}]"#,
            MAX_FRAME_BYTES_CEILING
        )
        .unwrap_err(),
        WireFrameError::MalformedJsonRpc {
            reason_code: "not_json_object"
        }
    );
    assert_eq!(
        codec::parse_incoming_frame(
            r#"{"jsonrpc":"1.0","id":1,"method":"ping","params":{}}"#,
            MAX_FRAME_BYTES_CEILING
        )
        .unwrap_err(),
        WireFrameError::MalformedJsonRpc {
            reason_code: "wrong_jsonrpc_version"
        }
    );
    assert!(matches!(
        codec::parse_incoming_frame(&" ".repeat(128), 64),
        Err(WireFrameError::FrameTooLarge {
            bytes: 128,
            max_bytes: 64
        })
    ));
}

#[tokio::test]
async fn wire_server_dispatches_rpcs_concurrently_without_head_of_line_blocking() {
    let fake = FakeChannelDriver::new(CapabilityProfile::FullBot);
    fake.set_slow_history_delay(Some(Duration::from_millis(250)));
    let wire = Arc::new(
        connect_duplex_wire(Arc::new(fake), WireTiming::default())
            .await
            .expect("connect duplex wire"),
    );

    let now = TimestampMs::now_utc();
    let w1 = wire.clone();
    let slow_task = tokio::spawn(async move {
        w1.list_history(HistoryReq {
            space_id: RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
            from_ms: TimestampMs::new(now.as_i64() - 60_000),
            to_ms: TimestampMs::new(now.as_i64() + 60_000),
            limit: 10,
            order: HistoryOrder::Asc,
            page_token: None,
        })
        .await
    });

    // Give list_history a moment to enter the server handler.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let started = Instant::now();
    wire.ping().await.expect("concurrent ping must succeed");
    let ping_elapsed = started.elapsed();
    assert!(
        ping_elapsed < Duration::from_millis(120),
        "ping was head-of-line blocked by slow list_history: took {ping_elapsed:?}"
    );
    slow_task
        .await
        .expect("join")
        .expect("slow list_history completed");
}

#[tokio::test]
async fn wire_ndjson_periodic_ping_keeps_alive_and_silence_closes_dead_peer() {
    // 1. Live peer with tight silence (120ms) and faster ping_interval (30ms) stays alive past 200ms.
    let fake = FakeChannelDriver::new(CapabilityProfile::FullBot);
    let timing = WireTiming {
        ping: Duration::from_millis(30),
        silence: Duration::from_millis(120),
        ..WireTiming::default()
    };
    let wire = connect_duplex_wire(Arc::new(fake), timing)
        .await
        .expect("connect duplex wire");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !wire.is_closed(),
        "periodic ping must keep idle NDJSON connection alive past silence window"
    );
    wire.ping().await.expect("ping after idle keepalive");

    // 2. Peer that stops responding after hello triggers silence timeout and closes session.
    let fake_dead = FakeChannelDriver::new(CapabilityProfile::FullBot);
    let hello = fake_dead.hello().await.expect("hello");
    let (client_io, server_io) = tokio::io::duplex(32 * 1024);
    let _stalled = tokio::spawn(async move {
        let (r, mut w) = tokio::io::split(server_io);
        let mut reader = BufReader::new(r);
        let mut line = String::new();
        let _ = reader.read_line(&mut line).await;
        if let Ok(IncomingFrame::Request { id, .. }) =
            codec::parse_incoming_frame(&line, MAX_FRAME_BYTES_CEILING)
        {
            let ok = codec::encode_ok_response(id, &hello, MAX_FRAME_BYTES_CEILING).expect("ok");
            let _ = w.write_all(format!("{ok}\n").as_bytes()).await;
            let _ = w.flush().await;
        }
        // Hold socket open silently without ever replying to pings.
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let dead_wire = WireChannelDriver::connect_ndjson_stream(
        client_io,
        MediaChannel::Disabled,
        WireTiming {
            ping: Duration::from_millis(25),
            silence: Duration::from_millis(90),
            call: Duration::from_millis(250),
            ..WireTiming::default()
        },
    )
    .await
    .expect("handshake ok");
    tokio::time::sleep(Duration::from_millis(180)).await;
    assert!(
        dead_wire.is_closed(),
        "stalled NDJSON peer must be closed after silence timeout"
    );
}

#[tokio::test]
async fn wire_client_closes_fail_closed_on_malformed_batch_and_backpressure_overflow() {
    // 1. Malformed `changes.batch` notification closes session fail-closed (M4).
    let fake = FakeChannelDriver::new(CapabilityProfile::FullBot);
    let hello = fake.hello().await.expect("hello");
    let (client_io, server_io) = tokio::io::duplex(32 * 1024);
    let _rogue = tokio::spawn(async move {
        let (r, mut w) = tokio::io::split(server_io);
        let mut reader = BufReader::new(r);
        let mut line = String::new();
        let _ = reader.read_line(&mut line).await;
        if let Ok(IncomingFrame::Request { id, .. }) =
            codec::parse_incoming_frame(&line, MAX_FRAME_BYTES_CEILING)
        {
            let ok = codec::encode_ok_response(id, &hello, MAX_FRAME_BYTES_CEILING).expect("ok");
            let _ = w.write_all(format!("{ok}\n").as_bytes()).await;
            let _ = w.flush().await;
        }
        // Push an invalid `changes.batch` notification (missing required fields).
        let bad = format!(
            r#"{{"jsonrpc":"2.0","method":"{METHOD_CHANGES_BATCH}","params":{{"corrupt":true}}}}"#
        );
        let _ = w.write_all(format!("{bad}\n").as_bytes()).await;
        let _ = w.flush().await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    });

    let wire = WireChannelDriver::connect_ndjson_stream(
        client_io,
        MediaChannel::Disabled,
        WireTiming::default(),
    )
    .await
    .expect("handshake ok");
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        wire.is_closed(),
        "malformed changes.batch MUST close session fail-closed"
    );

    // 2. Subscriber backpressure overflow closes session fail-closed instead of dropping batches.
    let fake_bp = FakeChannelDriver::new(CapabilityProfile::FullBot);
    let mut hello_bp = fake_bp.hello().await.expect("hello");
    hello_bp.limits.max_unacked_batches = 2;
    let (client_bp, server_bp) = tokio::io::duplex(64 * 1024);
    let _flood = tokio::spawn(async move {
        let (r, mut w) = tokio::io::split(server_bp);
        let mut reader = BufReader::new(r);
        let mut line = String::new();
        // hello
        let _ = reader.read_line(&mut line).await;
        if let Ok(IncomingFrame::Request { id, .. }) =
            codec::parse_incoming_frame(&line, MAX_FRAME_BYTES_CEILING)
        {
            let ok = codec::encode_ok_response(id, &hello_bp, MAX_FRAME_BYTES_CEILING).expect("ok");
            let _ = w.write_all(format!("{ok}\n").as_bytes()).await;
            let _ = w.flush().await;
        }
        // subscribe
        line.clear();
        let _ = reader.read_line(&mut line).await;
        if let Ok(IncomingFrame::Request { id, .. }) =
            codec::parse_incoming_frame(&line, MAX_FRAME_BYTES_CEILING)
        {
            let sub_res = steve_channel_api::SubscribeRes {
                subscription: "sub_flood".into(),
                watermark_ms: TimestampMs::now_utc(),
                resumed: false,
                next_seq: 1,
            };
            let ok = codec::encode_ok_response(id, &sub_res, MAX_FRAME_BYTES_CEILING).expect("ok");
            let _ = w.write_all(format!("{ok}\n").as_bytes()).await;
            let _ = w.flush().await;
        }
        // Flood 8 batches (exceeds channel cap 2 * 2 = 4) without waiting for ack.
        for seq in 1..=8u64 {
            let batch = steve_channel_api::InboundBatch {
                subscription: "sub_flood".into(),
                seq,
                cursor: format!("seq:{seq}").into(),
                events: Vec::new(),
            };
            let note =
                codec::encode_notification(METHOD_CHANGES_BATCH, &batch, MAX_FRAME_BYTES_CEILING)
                    .expect("note");
            if w.write_all(format!("{note}\n").as_bytes()).await.is_err() {
                break;
            }
            let _ = w.flush().await;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    });

    let wire_bp = WireChannelDriver::connect_ndjson_stream(
        client_bp,
        MediaChannel::Disabled,
        WireTiming::default(),
    )
    .await
    .expect("handshake ok");
    let (_sub, _rx_not_drained) = wire_bp
        .subscribe(SubscribeReq {
            from: SubscribeFrom::Now,
        })
        .await
        .expect("subscribe");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        wire_bp.is_closed(),
        "exceeding subscriber backpressure window MUST close session instead of silently dropping"
    );
}

#[tokio::test]
async fn ndjson_server_enforces_hello_first_exact_version_and_client_refuses_rogue_request() {
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));

    // 1. ping before hello -> NotReady + close.
    let (mut client, server) = tokio::io::duplex(32 * 1024);
    let srv = tokio::spawn(serve_ndjson_connection(
        server,
        fake.clone(),
        MAX_FRAME_BYTES_CEILING,
        Duration::from_secs(5),
    ));
    let ping_req = codec::encode_request(1, METHOD_PING, &EmptyParams {}, MAX_FRAME_BYTES_CEILING)
        .expect("encode ping");
    client
        .write_all(format!("{ping_req}\n").as_bytes())
        .await
        .expect("write ping");
    client.flush().await.expect("flush");
    let mut reader = BufReader::new(client);
    let mut line = String::new();
    reader.read_line(&mut line).await.expect("read reply");
    match codec::parse_incoming_frame(&line, MAX_FRAME_BYTES_CEILING).expect("parse") {
        IncomingFrame::Response {
            id: 1,
            result: Err(err),
        } => assert_eq!(err.code, ChannelErrorCode::NotReady),
        other => panic!("expected NotReady error response, got {other:?}"),
    }
    srv.await.expect("server exited cleanly");

    // 2. Wrong protocol_version (v1) -> UnsupportedVersion { supported: [2] }.
    let (mut client, server) = tokio::io::duplex(32 * 1024);
    let srv = tokio::spawn(serve_ndjson_connection(
        server,
        fake.clone(),
        MAX_FRAME_BYTES_CEILING,
        Duration::from_secs(5),
    ));
    let bad_hello = codec::encode_request(
        1,
        METHOD_HELLO,
        &HelloParams {
            protocol_version: 1,
            hub_version: "0.0.0-test".to_owned(),
            time_ms: TimestampMs::now_utc(),
            enabled_capabilities: Vec::new(),
        },
        MAX_FRAME_BYTES_CEILING,
    )
    .expect("encode v1 hello");
    client
        .write_all(format!("{bad_hello}\n").as_bytes())
        .await
        .expect("write bad hello");
    client.flush().await.expect("flush");
    let mut reader = BufReader::new(client);
    let mut line = String::new();
    reader.read_line(&mut line).await.expect("read reply");
    match codec::parse_incoming_frame(&line, MAX_FRAME_BYTES_CEILING).expect("parse") {
        IncomingFrame::Response {
            id: 1,
            result: Err(err),
        } => {
            assert_eq!(err.code, ChannelErrorCode::UnsupportedVersion);
            assert_eq!(
                err.detail,
                ErrorDetail::UnsupportedVersion { supported: vec![2] }
            );
        }
        other => panic!("expected UnsupportedVersion, got {other:?}"),
    }
    srv.await.expect("server exited cleanly");

    // 3. Server-initiated rogue RPC -> client replies CapabilityUnsupported and stays alive.
    let hello = fake.hello().await.expect("hello");
    let pong_ts = TimestampMs::now_utc();
    let (client_io, server_io) = tokio::io::duplex(32 * 1024);
    let srv = tokio::spawn(async move {
        let (r, mut w) = tokio::io::split(server_io);
        let mut reader = BufReader::new(r);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read hello");
        let IncomingFrame::Request { id, method, .. } =
            codec::parse_incoming_frame(&line, MAX_FRAME_BYTES_CEILING).expect("parse")
        else {
            panic!("expected hello");
        };
        assert_eq!(method, METHOD_HELLO);
        let ok = codec::encode_ok_response(id, &hello, MAX_FRAME_BYTES_CEILING).expect("ok");
        w.write_all(format!("{ok}\n").as_bytes()).await.unwrap();
        w.flush().await.unwrap();

        let rogue =
            codec::encode_request(77, "plugin.probe", &EmptyParams {}, MAX_FRAME_BYTES_CEILING)
                .expect("rogue");
        w.write_all(format!("{rogue}\n").as_bytes()).await.unwrap();
        w.flush().await.unwrap();

        line.clear();
        reader.read_line(&mut line).await.expect("read rogue reply");
        match codec::parse_incoming_frame(&line, MAX_FRAME_BYTES_CEILING).expect("parse") {
            IncomingFrame::Response {
                id: 77,
                result: Err(err),
            } => assert_eq!(err.code, ChannelErrorCode::CapabilityUnsupported),
            other => panic!("expected CapabilityUnsupported, got {other:?}"),
        }

        line.clear();
        reader.read_line(&mut line).await.expect("read ping");
        let IncomingFrame::Request { id, method, .. } =
            codec::parse_incoming_frame(&line, MAX_FRAME_BYTES_CEILING).expect("parse")
        else {
            panic!("expected ping");
        };
        assert_eq!(method, METHOD_PING);
        let pong =
            codec::encode_ok_response(id, &PingRes { time_ms: pong_ts }, MAX_FRAME_BYTES_CEILING)
                .expect("pong");
        w.write_all(format!("{pong}\n").as_bytes()).await.unwrap();
        w.flush().await.unwrap();
    });

    let wire = WireChannelDriver::connect_ndjson_stream(
        client_io,
        MediaChannel::Disabled,
        WireTiming::default(),
    )
    .await
    .expect("handshake ok");
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(wire.ping().await.expect("ping after rogue"), pong_ts);
    srv.await.expect("mock server done");
}

#[test]
fn channel_error_converts_into_steve_types_error() {
    let auth: steve_types::Error = ChannelError::simple(
        ChannelErrorCode::AuthRevoked,
        RetryDirective::Never,
        ErrorScope::Connection,
    )
    .into();
    assert_eq!(auth.code, steve_types::Code::Unauthenticated);
    assert_eq!(auth.retry, steve_types::Retry::Never);

    let not_found: steve_types::Error = ChannelError::simple(
        ChannelErrorCode::SpaceNotFound,
        RetryDirective::Never,
        ErrorScope::TargetSpace,
    )
    .into();
    assert_eq!(not_found.code, steve_types::Code::NotFound);

    let invalid: steve_types::Error = ChannelError::invalid_field("content", "empty").into();
    assert_eq!(invalid.code, steve_types::Code::Invalid);

    let rate_limited: steve_types::Error = ChannelError::rate_limited(Some(5_000)).into();
    assert_eq!(rate_limited.code, steve_types::Code::RateLimited);
    assert_eq!(
        rate_limited.retry,
        steve_types::Retry::Later {
            after_ms: Some(5_000)
        }
    );
}

#[tokio::test]
async fn conformance_rejects_control_chars_and_undeclared_work_location() {
    use steve_channel_api::{DirectorySpec, OrgMemberProfile, WorkLocation};

    let cfg = ConformanceConfig::default();

    // 1. Control character inside work_location must fail conformance.
    let bad_chars = FakeChannelDriver::new(CapabilityProfile::DelegatedUser);
    let mut tenant = bad_chars.hello().await.expect("hello").tenant;
    tenant.verified_domains = vec!["example.com".to_owned()];
    bad_chars.set_tenant(
        tenant.clone(),
        Some(OrgMemberProfile {
            department_chain: Vec::new(),
            title: Some("Staff Engineer".to_owned()),
            work_location: Some(WorkLocation {
                city: Some("Zurich\nPromptInject".to_owned()),
                region: None,
                country_code: Some("CH".to_owned()),
                site: None,
            }),
            manager_id: None,
            active: true,
        }),
    );
    let harness = FakeDriverHarness::new(bad_chars.clone(), cfg.peer.clone());
    let report = ConformanceSuite::run(&bad_chars, Some(&harness), &cfg).await;
    assert!(!report.is_certified(), "control chars must fail");
    let failed_names: Vec<&str> = report.failures().into_iter().map(|c| c.name).collect();
    assert!(
        failed_names.contains(&"tenant_classification_and_account_key")
            && failed_names.contains(&"directory_self_context_bounded"),
        "expected directory validation failures, got {failed_names:?}"
    );

    // 2. Sending work_location without declaring `provides_work_location: true` fails conformance.
    let undeclared = FakeChannelDriver::new(CapabilityProfile::DelegatedUser);
    let mut caps = undeclared.hello().await.expect("hello").capabilities;
    caps.directory = CapabilityState::available(DirectorySpec {
        supports_self_context: true,
        supports_people_lookup: true,
        supports_department_list: true,
        supports_department_members: true,
        supports_search: true,
        provides_reporting_line: true,
        provides_work_location: false,
        max_page_limit: 50,
    });
    undeclared.set_capabilities(caps);
    let h2 = FakeDriverHarness::new(undeclared.clone(), cfg.peer.clone());
    let report2 = ConformanceSuite::run(&undeclared, Some(&h2), &cfg).await;
    assert!(
        !report2.is_certified(),
        "undeclared work_location must fail"
    );
    let failed_names2: Vec<&str> = report2.failures().into_iter().map(|c| c.name).collect();
    assert!(
        failed_names2.contains(&"directory_self_context_bounded")
            && failed_names2.contains(&"tenant_classification_and_account_key"),
        "expected capability honesty failure, got {failed_names2:?}"
    );

    // 3. Clearing work_location when `provides_work_location` is false passes conformance.
    let cleared = FakeChannelDriver::new(CapabilityProfile::DelegatedUser);
    let mut cleared_caps = cleared.hello().await.expect("hello").capabilities;
    cleared_caps.directory = CapabilityState::available(DirectorySpec {
        supports_self_context: true,
        supports_people_lookup: true,
        supports_department_list: true,
        supports_department_members: true,
        supports_search: true,
        provides_reporting_line: true,
        provides_work_location: false,
        max_page_limit: 50,
    });
    cleared.set_capabilities(cleared_caps);
    cleared.set_tenant(
        tenant,
        Some(OrgMemberProfile {
            department_chain: Vec::new(),
            title: Some("Staff Engineer".to_owned()),
            work_location: None,
            manager_id: None,
            active: true,
        }),
    );
    let h3 = FakeDriverHarness::new(cleared.clone(), cfg.peer.clone());
    let report3 = ConformanceSuite::run(&cleared, Some(&h3), &cfg).await;
    report3.assert_certified();
}
