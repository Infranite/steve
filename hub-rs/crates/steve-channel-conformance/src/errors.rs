//! Group `G5`: Structured upstream error & rate-limit taxonomy (`ChannelErrorCode`,
//! `RetryDirective`, `ErrorScope`, `ErrorDetail`) and post-error transport resilience.

use steve_channel_api::{
    ChannelDriver, ChannelError, ChannelErrorCode, ChannelHello, ContentBlock, ContentProvenance,
    ErrorDetail, ErrorScope, IdempotencyKey, MessageContent, OutboundTarget, RemoteSpaceId,
    RetryDirective, SendMessageReq, WritePolicy,
};

use crate::{CaseReport, ConformanceConfig, ConformanceHarness, SkipReason, SuiteGroup};

/// Margin added above `max_text_bytes` to verify deterministic `ContentTooLarge` rejection.
const OVERSIZE_TEXT_OVERFLOW_BYTES: usize = 16;

pub async fn run(
    driver: &dyn ChannelDriver,
    hello: &ChannelHello,
    harness: Option<&dyn ConformanceHarness>,
    cfg: &ConformanceConfig,
) -> Vec<CaseReport> {
    let mut out = Vec::new();
    let g = SuiteGroup::G5ErrorTaxonomy;
    let self_id = hello.self_principal.id.clone();

    // 1. Unknown space returns `SpaceNotFound` with `RetryDirective::Never`.
    let missing_space = driver
        .get_space(&RemoteSpaceId::from("sp_does_not_exist_g5"))
        .await;
    match missing_space {
        Err(err)
            if err.code == ChannelErrorCode::SpaceNotFound
                && err.retry == RetryDirective::Never =>
        {
            out.push(CaseReport::pass(g, "unknown_space_returns_space_not_found"));
        }
        other => out.push(CaseReport::fail(
            g,
            "unknown_space_returns_space_not_found",
            format!("expected SpaceNotFound/Never, got {other:?}"),
        )),
    }

    if hello.write_policy == WritePolicy::Forbidden {
        for name in [
            "invalid_request_and_oversized_content_typed_errors",
            "rate_limited_and_upstream_errors_preserve_retry_and_detail",
        ] {
            out.push(CaseReport::skip(
                g,
                name,
                SkipReason::WritePolicyRestricted(hello.write_policy),
            ));
        }
        return out;
    }

    // 2. Invalid idempotency key & oversized message return exact typed errors.
    let bad_idem = driver
        .send_message(SendMessageReq {
            idempotency_key: IdempotencyKey::from("bad key with spaces!"),
            expected_sender: self_id.clone(),
            expected_mode: hello.account_mode,
            target: OutboundTarget::main_timeline(cfg.space_id.clone()),
            content: MessageContent::plain("invalid key probe"),
            silent: false,
            suppress_link_previews: false,
        })
        .await;
    let bad_idem_ok = matches!(
        bad_idem,
        Err(e) if e.code == ChannelErrorCode::InvalidRequest && e.retry == RetryDirective::Never
    );

    let limits = hello.limits.clamped_to_ceiling();
    let big_bytes = limits.max_text_bytes + OVERSIZE_TEXT_OVERFLOW_BYTES;
    let oversized_ok = if big_bytes < limits.max_frame_bytes.saturating_sub(2048) {
        let oversized = driver
            .send_message(SendMessageReq {
                idempotency_key: cfg.idem_key("g5-oversized"),
                expected_sender: self_id.clone(),
                expected_mode: hello.account_mode,
                target: OutboundTarget::main_timeline(cfg.space_id.clone()),
                content: MessageContent::from_blocks(
                    vec![ContentBlock::CodeBlock {
                        language: None,
                        code: "x".repeat(big_bytes),
                    }],
                    ContentProvenance::default(),
                ),
                silent: false,
                suppress_link_previews: false,
            })
            .await;
        matches!(
            oversized,
            Err(e)
                if e.code == ChannelErrorCode::ContentTooLarge
                    && matches!(e.detail, ErrorDetail::LimitExceeded { .. })
        )
    } else {
        true
    };

    if bad_idem_ok && oversized_ok {
        out.push(CaseReport::pass(
            g,
            "invalid_request_and_oversized_content_typed_errors",
        ));
    } else {
        out.push(CaseReport::fail(
            g,
            "invalid_request_and_oversized_content_typed_errors",
            format!("bad_idem_ok={bad_idem_ok}, oversized_ok={oversized_ok}"),
        ));
    }

    // 3. Upstream fault taxonomy (RateLimited, UpstreamUnavailable, PermissionDenied,
    //    TargetForbidden) via harness + transport resilience check (`ping()` still succeeds).
    let Some(harness) = harness else {
        out.push(CaseReport::skip(
            g,
            "rate_limited_and_upstream_errors_preserve_retry_and_detail",
            SkipReason::HarnessNotProvided,
        ));
        return out;
    };

    let faults: [(&str, ChannelError); 4] = [
        (
            "rate_limited",
            ChannelError::rate_limited(Some(1_500)).with_platform_raw_code("429"),
        ),
        (
            "upstream_unavailable",
            ChannelError::simple(
                ChannelErrorCode::UpstreamUnavailable,
                RetryDirective::Backoff,
                ErrorScope::Connection,
            ),
        ),
        (
            "missing_scope",
            ChannelError::missing_permission("im:message:send"),
        ),
        ("target_forbidden", ChannelError::target_forbidden()),
    ];

    let mut fault_failures = Vec::new();
    let mut supported_any = false;
    for (idx, (label, expected)) in faults.iter().enumerate() {
        if !harness.fail_next_send_with(expected.clone()).await {
            continue;
        }
        supported_any = true;
        let res = driver
            .send_message(SendMessageReq {
                idempotency_key: cfg.idem_key(&format!("g5-fault-{idx}")),
                expected_sender: self_id.clone(),
                expected_mode: hello.account_mode,
                target: OutboundTarget::main_timeline(cfg.space_id.clone()),
                content: MessageContent::plain(format!("fault probe {label}")),
                silent: false,
                suppress_link_previews: false,
            })
            .await;
        match res {
            Err(actual)
                if actual.code == expected.code
                    && actual.retry == expected.retry
                    && actual.scope == expected.scope
                    && actual.detail == expected.detail => {}
            other => fault_failures.push(format!("{label}: got {other:?}")),
        }
    }

    if !supported_any {
        out.push(CaseReport::skip(
            g,
            "rate_limited_and_upstream_errors_preserve_retry_and_detail",
            SkipReason::HarnessNotProvided,
        ));
    } else if !fault_failures.is_empty() {
        out.push(CaseReport::fail(
            g,
            "rate_limited_and_upstream_errors_preserve_retry_and_detail",
            fault_failures.join("; "),
        ));
    } else if driver.ping().await.is_err() {
        out.push(CaseReport::fail(
            g,
            "rate_limited_and_upstream_errors_preserve_retry_and_detail",
            "session became unusable after upstream error responses",
        ));
    } else {
        out.push(CaseReport::pass(
            g,
            "rate_limited_and_upstream_errors_preserve_retry_and_detail",
        ));
    }

    out
}
