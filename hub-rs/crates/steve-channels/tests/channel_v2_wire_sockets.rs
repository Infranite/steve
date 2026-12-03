//! End-to-end OS socket wire conformance tests for `channel.v2`:
//! - Real Unix Domain Socket listener (`UnixChannelServer`) + `ConformanceSuite::run_unix`
//!   (NDJSON JSON-RPC 2.0 + `SMV2` binary media over the same Unix socket file).
//! - Real loopback WebSocket + same-origin HTTP `/v2/media` (`WsChannelServer`) +
//!   `ConformanceSuite::run_ws` + Bearer authentication enforcement.
//!
//! Separated from `channel_v2_conformance.rs` because OS `connect()` calls (`AF_UNIX` path
//! sockets and `127.0.0.1` TCP) require an environment without Seatbelt connect restrictions
//! (e.g. CI or unsandboxed local runs). Hermetic `UnixStream::pair()`, `DuplexStream`, and
//! `tower::ServiceExt::oneshot` coverage of the same wire code lives in
//! `channel_v2_conformance.rs`.

#[path = "support/v2_harness.rs"]
mod v2_harness;

use std::sync::Arc;

use steve_channel_api::ChannelErrorCode;
use steve_channel_conformance::{ConformanceConfig, ConformanceSuite, SuiteGroup};
#[cfg(unix)]
use steve_channel_wire::UnixChannelServer;
use steve_channel_wire::{DEFAULT_TEST_WS_TOKEN, WireChannelDriver, WireTiming, WsChannelServer};
use steve_channels::fake::v2::{CapabilityProfile, FakeChannelDriver};
use v2_harness::FakeDriverHarness;

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_wire_and_smv2_media_passes_certified_conformance() {
    for profile in [CapabilityProfile::FullBot, CapabilityProfile::DelegatedUser] {
        let cfg = ConformanceConfig::default();
        let dir = tempfile::tempdir().expect("tempdir");
        let fake = FakeChannelDriver::new(profile);
        let harness = FakeDriverHarness::new(fake.clone(), cfg.peer.clone());
        let server = UnixChannelServer::bind(dir.path().join("run.sock"), Arc::new(fake))
            .expect("bind unix wire server");
        let report = ConformanceSuite::run_unix(
            server.socket_path(),
            WireTiming::default(),
            Some(&harness),
            &cfg,
        )
        .await
        .expect("run unix conformance");
        report.assert_certified();
        for group in SuiteGroup::ALL {
            assert!(
                !report.cases_in(group).is_empty(),
                "unix wire profile {profile:?} missing cases in {}",
                group.code()
            );
        }
    }
}

#[tokio::test]
async fn ws_wire_and_http_media_passes_certified_conformance() {
    for profile in [CapabilityProfile::FullBot, CapabilityProfile::DelegatedUser] {
        let cfg = ConformanceConfig::default();
        let fake = FakeChannelDriver::new(profile);
        let harness = FakeDriverHarness::new(fake.clone(), cfg.peer.clone());
        let server = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, Arc::new(fake))
            .await
            .expect("start ws wire server");

        let report = ConformanceSuite::run_ws(
            &server.ws_url(),
            server.token(),
            None,
            WireTiming::default(),
            Some(&harness),
            &cfg,
        )
        .await
        .expect("run ws conformance");
        report.assert_certified();
        for group in SuiteGroup::ALL {
            assert!(
                !report.cases_in(group).is_empty(),
                "ws wire profile {profile:?} missing cases in {}",
                group.code()
            );
        }
    }
}

#[tokio::test]
async fn ws_wire_rejects_wrong_bearer_token_with_auth_revoked() {
    let fake = FakeChannelDriver::new(CapabilityProfile::FullBot);
    let server = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, Arc::new(fake))
        .await
        .expect("start ws wire server");

    let err = WireChannelDriver::connect_ws(
        &server.ws_url(),
        "wrong-token-of-sufficient-length-0123456",
        None,
        WireTiming::default(),
    )
    .await
    .err()
    .expect("wrong token must fail");
    assert_eq!(err.code, ChannelErrorCode::AuthRevoked);
}
