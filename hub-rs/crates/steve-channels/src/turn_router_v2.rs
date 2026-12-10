//! Event-driven router forwarding space-scoped `steve-core` [`WorkLiveEvent`]s
//! (`space: Some("chan:<space_id>")`) into active Bot [`crate::live_turn::LiveTurnBridge`] turns.
//!
//! Web chat (`space: None`) is completely ignored here so main Web Chat turns never bleed into IM
//! live cards, and channel live events never interfere with main Web Chat.

use steve_types::{LiveEvent, Notification, WorkLiveEvent};
use tokio::sync::mpsc;

use crate::Channels;
use crate::conversations;

const fn live_event_kind(event: &WorkLiveEvent) -> &'static str {
    match event {
        WorkLiveEvent::SteveThinking { .. } => "thinking",
        WorkLiveEvent::SteveDraft { .. } => "draft",
        WorkLiveEvent::SteveTool { .. } => "tool",
        WorkLiveEvent::SteveProgress { .. } => "progress",
        _ => "other",
    }
}

fn live_event_origin_key(ch: &Channels, live: &WorkLiveEvent) -> Option<String> {
    let mid = match live {
        WorkLiveEvent::SteveDraft { mid, .. }
        | WorkLiveEvent::SteveTool { mid, .. }
        | WorkLiveEvent::SteveProgress { mid, .. } => mid.as_str(),
        WorkLiveEvent::SteveThinking { mid: Some(mid), .. } => mid.as_str(),
        WorkLiveEvent::SteveThinking { mid: None, .. } | WorkLiveEvent::Event { .. } => {
            return None;
        }
    };
    if mid.is_empty() {
        return None;
    }
    if let Ok(Some(msg)) = ch.store().messages().get(mid)
        && let Some(origin) = msg.meta.get("origin").and_then(|v| v.as_str())
        && !origin.is_empty()
    {
        return Some(origin.to_owned());
    }
    Some(mid.to_owned())
}

/// Routes one [`WorkLiveEvent`] to the matching active Bot live turn(s) bound to its
/// `chan:<space_id>` space and turn origin.
///
/// Returns the number of active turns that accepted the forwarded event.
pub async fn route_work_live_event(ch: &Channels, live: &WorkLiveEvent) -> usize {
    let Some(conv_space) = live.space() else {
        return 0;
    };
    let Some(hub_space_id) = conversations::space_of_conv(conv_space) else {
        return 0;
    };
    let origin_key = live_event_origin_key(ch, live);
    let turns = ch
        .live_turns()
        .match_turns_for_live_event(hub_space_id, origin_key.as_deref());
    if turns.is_empty() {
        return 0;
    }

    let kind = live_event_kind(live);
    let mut forwarded = 0usize;
    for (conn_id, turn_id) in turns {
        let Some(bound) = ch.drivers().get(&conn_id) else {
            metrics::counter!(
                "steve_channel_v2_turn_router_events_total",
                "kind" => kind,
                "outcome" => "no_driver",
            )
            .increment(1);
            continue;
        };
        match ch
            .live_turns()
            .forward_work_live_event_with_store(&bound, Some(ch.store()), &turn_id, live, ch.now())
            .await
        {
            Ok(pushed) => {
                forwarded += pushed;
                metrics::counter!(
                    "steve_channel_v2_turn_router_events_total",
                    "kind" => kind,
                    "outcome" => if pushed > 0 { "forwarded" } else { "coalesced" },
                )
                .increment(1);
            }
            Err(err) => {
                tracing::debug!(
                    connection = %conn_id,
                    turn_id = %turn_id,
                    space_id = hub_space_id,
                    "channel.v2 turn router forward failed: {err}"
                );
                metrics::counter!(
                    "steve_channel_v2_turn_router_events_total",
                    "kind" => kind,
                    "outcome" => "error",
                )
                .increment(1);
            }
        }
    }
    forwarded
}

/// Background loop reading space-scoped live notifications from the Hub event bus and streaming
/// them into active Bot live turns.
pub async fn run_v2_turn_router(ch: Channels, mut events: mpsc::Receiver<Notification>) {
    while let Some(notif) = events.recv().await {
        if let Some(LiveEvent::Work(live)) = notif.event.as_live() {
            let _ = route_work_live_event(&ch, live).await;
        }
    }
}
