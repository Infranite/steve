//! Group `G6`: Operations, liveness (`ping`), `health()`, `AuthStateChanged` transitions, and
//! graceful `disconnect(revoke_upstream: true)` with structured `RevokeStatus`.

use steve_channel_api::{
    AuthState, ChannelDriver, ChannelHello, DisconnectReq, InboundEvent, RevokeStatus,
    SubscribeFrom, SubscribeReq, TimestampMs, WritePolicy,
};

use crate::{
    CaseReport, ConformanceConfig, ConformanceHarness, SkipReason, SuiteGroup, next_matching_event,
};

pub async fn run(
    driver: &dyn ChannelDriver,
    hello: &ChannelHello,
    harness: Option<&dyn ConformanceHarness>,
    cfg: &ConformanceConfig,
) -> Vec<CaseReport> {
    let mut out = Vec::new();
    let g = SuiteGroup::G6OpsDrain;

    // 1. `ping()` returns a valid in-bounds UTC timestamp.
    let now = TimestampMs::now_utc();
    match driver.ping().await {
        Ok(ts) if ts.is_in_bounds(now) => out.push(CaseReport::pass(g, "ping_returns_valid_time")),
        other => out.push(CaseReport::fail(
            g,
            "ping_returns_valid_time",
            format!("expected in-bounds TimestampMs, got {other:?}"),
        )),
    }

    // 2. `health()` matches baseline handshake auth_state & write_policy.
    match driver.health().await {
        Ok(h) if h.auth_state == hello.auth_state && h.write_policy == hello.write_policy => {
            out.push(CaseReport::pass(g, "health_matches_handshake_state"));
        }
        other => out.push(CaseReport::fail(
            g,
            "health_matches_handshake_state",
            format!(
                "health mismatch against hello ({:?}/{:?}): {other:?}",
                hello.auth_state, hello.write_policy
            ),
        )),
    }

    // 3. `AuthStateChanged` propagates over the stream and updates `health()` + live `hello()`.
    if let Some(harness) = harness {
        let (_sub, mut rx) = match driver
            .subscribe(SubscribeReq {
                from: SubscribeFrom::Now,
            })
            .await
        {
            Ok(pair) => pair,
            Err(e) => {
                out.push(CaseReport::fail(
                    g,
                    "auth_state_changed_updates_stream_and_health",
                    format!("subscribe failed: {e}"),
                ));
                return out;
            }
        };
        if harness
            .set_auth_and_write_policy(
                AuthState::Degraded,
                WritePolicy::Forbidden,
                Some("token_expiring".to_owned()),
            )
            .await
        {
            let got_event = next_matching_event(driver, &mut rx, cfg.event_timeout, |ev| {
                matches!(
                    ev,
                    InboundEvent::AuthStateChanged(a)
                        if a.auth_state == AuthState::Degraded
                            && a.write_policy == WritePolicy::Forbidden
                )
            })
            .await;
            let health_updated = matches!(
                driver.health().await,
                Ok(h) if h.auth_state == AuthState::Degraded
                    && h.write_policy == WritePolicy::Forbidden
            );
            // Restore original state before disconnect.
            let _ = harness
                .set_auth_and_write_policy(hello.auth_state, hello.write_policy, None)
                .await;
            if got_event.is_some() && health_updated {
                out.push(CaseReport::pass(
                    g,
                    "auth_state_changed_updates_stream_and_health",
                ));
            } else {
                out.push(CaseReport::fail(
                    g,
                    "auth_state_changed_updates_stream_and_health",
                    format!(
                        "got_event={}, health_updated={health_updated}",
                        got_event.is_some()
                    ),
                ));
            }
        } else {
            out.push(CaseReport::skip(
                g,
                "auth_state_changed_updates_stream_and_health",
                SkipReason::HarnessNotProvided,
            ));
        }
    } else {
        out.push(CaseReport::skip(
            g,
            "auth_state_changed_updates_stream_and_health",
            SkipReason::HarnessNotProvided,
        ));
    }

    // 4. Graceful `disconnect(revoke_upstream: true)` returns a typed `RevokeStatus` (and when
    //    `Unsupported`/`Failed`, carries structured `reason_code` or `manual_command`).
    match driver
        .disconnect(DisconnectReq {
            revoke_upstream: true,
        })
        .await
    {
        Ok(res) => match res.revoke_status {
            RevokeStatus::Revoked | RevokeStatus::Skipped => {
                out.push(CaseReport::pass(g, "graceful_disconnect_and_revoke_status"));
            }
            RevokeStatus::Unsupported | RevokeStatus::Failed => {
                if res.reason_code.is_some() || res.manual_command.is_some() {
                    out.push(CaseReport::pass(g, "graceful_disconnect_and_revoke_status"));
                } else {
                    out.push(CaseReport::fail(
                        g,
                        "graceful_disconnect_and_revoke_status",
                        "Unsupported/Failed revoke_status must supply reason_code or manual_command",
                    ));
                }
            }
        },
        Err(err) => out.push(CaseReport::fail(
            g,
            "graceful_disconnect_and_revoke_status",
            format!("disconnect(revoke_upstream: true) failed: {err}"),
        )),
    }

    out
}
