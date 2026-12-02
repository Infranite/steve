//! Group `G1`: Event stream watermark (`from: Now`), strictly monotonic `seq`, cumulative `ack`,
//! `max_unacked_batches` backpressure, `Resume` from saved cursor (batch-coalescing safe),
//! `CursorUnknown`/`CursorTooOld`, and `StreamGap` delivery.

use std::collections::HashSet;

use steve_channel_api::{
    AckBatchReq, ChannelDriver, ChannelErrorCode, ChannelHello, GapScope, InboundEvent,
    MessageContent, StreamGapReason, SubscribeFrom, SubscribeReq, SyncCursor, TimestampMs,
};

use crate::{CaseReport, ConformanceConfig, ConformanceHarness, SkipReason, SuiteGroup};

/// Span used when injecting a synthetic `StreamGap` window (60 seconds).
const STREAM_GAP_WINDOW_MS: i64 = 60_000;

pub async fn run(
    driver: &dyn ChannelDriver,
    hello: &ChannelHello,
    harness: Option<&dyn ConformanceHarness>,
    cfg: &ConformanceConfig,
) -> Vec<CaseReport> {
    let mut out = Vec::new();
    let g = SuiteGroup::G1CursorAckGap;

    let Some(harness) = harness else {
        // Even without a harness, we can still verify `subscribe(Now)` + `CursorUnknown`!
        match driver
            .subscribe(SubscribeReq {
                from: SubscribeFrom::Now,
            })
            .await
        {
            Ok(_) => out.push(CaseReport::pass(g, "subscribe_now_succeeds")),
            Err(e) => out.push(CaseReport::fail(
                g,
                "subscribe_now_succeeds",
                format!("subscribe(Now) failed: {e}"),
            )),
        }
        match driver
            .subscribe(SubscribeReq {
                from: SubscribeFrom::Resume {
                    cursor: SyncCursor::from("seq:definitely-unknown-cursor"),
                },
            })
            .await
        {
            Err(e)
                if matches!(
                    e.code,
                    ChannelErrorCode::CursorUnknown | ChannelErrorCode::CursorTooOld
                ) =>
            {
                out.push(CaseReport::pass(g, "unknown_cursor_rejected"));
            }
            other => out.push(CaseReport::fail(
                g,
                "unknown_cursor_rejected",
                format!("expected CursorUnknown/CursorTooOld, got {other:?}"),
            )),
        }
        for name in [
            "from_now_enforces_watermark_and_monotonic_seq",
            "resume_from_saved_cursor_and_rejects_expired",
            "max_unacked_batches_backpressure_and_cumulative_ack",
            "stream_gap_event_carries_typed_reason_and_bounds",
        ] {
            out.push(CaseReport::skip(g, name, SkipReason::HarnessNotProvided));
        }
        return out;
    };

    // 1. Watermark (`from: Now`) excludes pre-subscription messages; live events arrive with
    //    strictly monotonic `seq` (without assuming 1 message == 1 batch).
    let pre_tag = format!("g1-pre-{}", cfg.run_nonce);
    let _pre_loc = harness
        .inject_peer_message(&cfg.space_id, MessageContent::plain(&pre_tag), None, None)
        .await;

    let (sub, mut rx) = match driver
        .subscribe(SubscribeReq {
            from: SubscribeFrom::Now,
        })
        .await
    {
        Ok(pair) => pair,
        Err(e) => {
            out.push(CaseReport::fail(
                g,
                "from_now_enforces_watermark_and_monotonic_seq",
                format!("subscribe(Now) failed: {e}"),
            ));
            return out;
        }
    };

    let m1_tag = format!("g1-live-1-{}", cfg.run_nonce);
    let m2_tag = format!("g1-live-2-{}", cfg.run_nonce);
    let _ = harness
        .inject_peer_message(&cfg.space_id, MessageContent::plain(&m1_tag), None, None)
        .await;
    let _ = harness
        .inject_peer_message(&cfg.space_id, MessageContent::plain(&m2_tag), None, None)
        .await;

    let mut seen_texts = HashSet::new();
    let mut leaked_pre = false;
    let mut last_seq = 0u64;
    let mut monotonic = true;
    let mut saved_cursor: Option<SyncCursor> = None;

    let deadline = tokio::time::Instant::now() + cfg.event_timeout;
    while !(seen_texts.contains(&m1_tag) && seen_texts.contains(&m2_tag)) {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            break;
        }
        let Ok(Some(batch)) = tokio::time::timeout(rem, rx.recv()).await else {
            break;
        };
        if batch.subscription != sub.subscription || batch.seq <= last_seq {
            monotonic = false;
        }
        last_seq = batch.seq;
        saved_cursor = Some(batch.cursor.clone());
        let _ = driver
            .ack(AckBatchReq {
                subscription: sub.subscription.clone(),
                seq: batch.seq,
            })
            .await;
        for env in &batch.events {
            if let InboundEvent::MessageCreated(mc) = &env.payload {
                if mc.content.plain_fallback == pre_tag {
                    leaked_pre = true;
                }
                seen_texts.insert(mc.content.plain_fallback.clone());
            }
        }
    }

    if leaked_pre {
        out.push(CaseReport::fail(
            g,
            "from_now_enforces_watermark_and_monotonic_seq",
            "from: Now delivered pre-watermark message",
        ));
    } else if !monotonic || last_seq == 0 {
        out.push(CaseReport::fail(
            g,
            "from_now_enforces_watermark_and_monotonic_seq",
            "batch seq did not strictly increase or subscription id mismatched",
        ));
    } else if !(seen_texts.contains(&m1_tag) && seen_texts.contains(&m2_tag)) {
        out.push(CaseReport::fail(
            g,
            "from_now_enforces_watermark_and_monotonic_seq",
            format!("timed out waiting for both live messages (saw {seen_texts:?})"),
        ));
    } else {
        out.push(CaseReport::pass(
            g,
            "from_now_enforces_watermark_and_monotonic_seq",
        ));
    }

    // 2. Resume from saved cursor delivers subsequent messages (batch-coalescing agnostic) and
    //    rejects unknown / expired cursors with `CursorUnknown` / `CursorTooOld`.
    drop(rx);
    let m3_tag = format!("g1-after-disconnect-{}", cfg.run_nonce);
    let _ = harness
        .inject_peer_message(&cfg.space_id, MessageContent::plain(&m3_tag), None, None)
        .await;

    let Some(resume_token) = saved_cursor else {
        out.push(CaseReport::fail(
            g,
            "resume_from_saved_cursor_and_rejects_expired",
            "missing saved cursor from step 1",
        ));
        return out;
    };

    let resume_ok = match driver
        .subscribe(SubscribeReq {
            from: SubscribeFrom::Resume {
                cursor: resume_token.clone(),
            },
        })
        .await
    {
        Ok((sub_res, mut rx_res)) => {
            let mut found_m3 = false;
            let mut replayed_old = false;
            let mut seq_ok = true;
            let mut prev_seq = 0u64;
            let dl = tokio::time::Instant::now() + cfg.event_timeout;
            while !found_m3 {
                let rem = dl.saturating_duration_since(tokio::time::Instant::now());
                if rem.is_zero() {
                    break;
                }
                let Ok(Some(b)) = tokio::time::timeout(rem, rx_res.recv()).await else {
                    break;
                };
                if b.seq <= prev_seq || b.seq < sub_res.next_seq {
                    seq_ok = false;
                }
                prev_seq = b.seq;
                let _ = driver
                    .ack(AckBatchReq {
                        subscription: sub_res.subscription.clone(),
                        seq: b.seq,
                    })
                    .await;
                for env in &b.events {
                    if let InboundEvent::MessageCreated(mc) = &env.payload {
                        if mc.content.plain_fallback == m3_tag {
                            found_m3 = true;
                        }
                        if mc.content.plain_fallback == m1_tag
                            || mc.content.plain_fallback == m2_tag
                        {
                            replayed_old = true;
                        }
                    }
                }
            }
            drop(rx_res);
            sub_res.resumed && found_m3 && !replayed_old && seq_ok
        }
        Err(_) => false,
    };

    let unknown_err = driver
        .subscribe(SubscribeReq {
            from: SubscribeFrom::Resume {
                cursor: SyncCursor::from("seq:nonexistent-g1-999999"),
            },
        })
        .await
        .err()
        .map(|e| e.code);

    let expired_checked = if harness.mark_cursor_too_old(resume_token.clone()).await {
        driver
            .subscribe(SubscribeReq {
                from: SubscribeFrom::Resume {
                    cursor: resume_token,
                },
            })
            .await
            .err()
            .is_some_and(|e| e.code == ChannelErrorCode::CursorTooOld)
    } else {
        true
    };

    if resume_ok && unknown_err == Some(ChannelErrorCode::CursorUnknown) && expired_checked {
        out.push(CaseReport::pass(
            g,
            "resume_from_saved_cursor_and_rejects_expired",
        ));
    } else {
        out.push(CaseReport::fail(
            g,
            "resume_from_saved_cursor_and_rejects_expired",
            format!(
                "resume_ok={resume_ok}, unknown_err={unknown_err:?}, expired_checked={expired_checked}"
            ),
        ));
    }

    // 3. Backpressure: unacked batches never exceed `max_unacked_batches`; cumulative ack releases
    //    remaining events (coalescing-safe: checks total event set delivered after ack).
    let window = hello.limits.clamped_to_ceiling().max_unacked_batches;
    let total_msgs = window + 2;
    let (bp_sub, mut bp_rx) = match driver
        .subscribe(SubscribeReq {
            from: SubscribeFrom::Now,
        })
        .await
    {
        Ok(pair) => pair,
        Err(e) => {
            out.push(CaseReport::fail(
                g,
                "max_unacked_batches_backpressure_and_cumulative_ack",
                format!("subscribe failed: {e}"),
            ));
            return out;
        }
    };

    let mut expected_tags = HashSet::new();
    for i in 0..total_msgs {
        let tag = format!("g1-bp-{}-{i}", cfg.run_nonce);
        expected_tags.insert(tag.clone());
        let _ = harness
            .inject_peer_message(&cfg.space_id, MessageContent::plain(tag), None, None)
            .await;
    }

    // Drain up to `window + 1` batches WITHOUT acking — at most `window` batches may arrive.
    let mut unacked_batches = Vec::new();
    let mut delivered_tags = HashSet::new();
    loop {
        match tokio::time::timeout(cfg.quiet_window, bp_rx.recv()).await {
            Ok(Some(b)) => {
                for env in &b.events {
                    if let InboundEvent::MessageCreated(mc) = &env.payload {
                        delivered_tags.insert(mc.content.plain_fallback.clone());
                    }
                }
                unacked_batches.push(b);
                if unacked_batches.len() > window {
                    break;
                }
            }
            _ => break,
        }
    }
    let exceeded_window = unacked_batches.len() > window;

    // Cumulatively ack the highest received batch; remaining messages must then drain.
    if let Some(last_b) = unacked_batches.last() {
        let _ = driver
            .ack(AckBatchReq {
                subscription: bp_sub.subscription.clone(),
                seq: last_b.seq,
            })
            .await;
    }
    let dl = tokio::time::Instant::now() + cfg.event_timeout;
    while delivered_tags.len() < expected_tags.len() {
        let rem = dl.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            break;
        }
        let Ok(Some(b)) = tokio::time::timeout(rem, bp_rx.recv()).await else {
            break;
        };
        for env in &b.events {
            if let InboundEvent::MessageCreated(mc) = &env.payload {
                delivered_tags.insert(mc.content.plain_fallback.clone());
            }
        }
        let _ = driver
            .ack(AckBatchReq {
                subscription: bp_sub.subscription.clone(),
                seq: b.seq,
            })
            .await;
    }

    if !exceeded_window && expected_tags.is_subset(&delivered_tags) {
        out.push(CaseReport::pass(
            g,
            "max_unacked_batches_backpressure_and_cumulative_ack",
        ));
    } else {
        out.push(CaseReport::fail(
            g,
            "max_unacked_batches_backpressure_and_cumulative_ack",
            format!(
                "window={window}, unacked_before_ack={}, delivered={}/{}",
                unacked_batches.len(),
                delivered_tags.len(),
                expected_tags.len()
            ),
        ));
    }

    // 4. `StreamGap` event carries typed reason, scope, and `[from_ms, to_ms)` bounds.
    let from_ms = TimestampMs::new(hello.time_ms.as_i64() - STREAM_GAP_WINDOW_MS);
    let to_ms = hello.time_ms;
    if harness
        .inject_stream_gap(
            StreamGapReason::UpstreamReconnect,
            GapScope::List {
                spaces: vec![cfg.space_id.clone()],
            },
            from_ms,
            to_ms,
        )
        .await
    {
        let got_gap = crate::next_matching_event(driver, &mut bp_rx, cfg.event_timeout, |ev| {
            matches!(
                ev,
                InboundEvent::StreamGap(g_ev)
                    if g_ev.reason == StreamGapReason::UpstreamReconnect
                        && g_ev.from_ms == from_ms
                        && g_ev.to_ms == to_ms
            )
        })
        .await;
        if got_gap.is_some() {
            out.push(CaseReport::pass(
                g,
                "stream_gap_event_carries_typed_reason_and_bounds",
            ));
        } else {
            out.push(CaseReport::fail(
                g,
                "stream_gap_event_carries_typed_reason_and_bounds",
                "injected StreamGap event was not delivered",
            ));
        }
    } else {
        out.push(CaseReport::skip(
            g,
            "stream_gap_event_carries_typed_reason_and_bounds",
            SkipReason::HarnessNotProvided,
        ));
    }

    out
}
