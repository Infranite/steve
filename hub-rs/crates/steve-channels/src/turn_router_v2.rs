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

/// Routes one [`WorkLiveEvent`] to every active Bot live turn bound to its `chan:<space_id>` space.
///
/// Returns the number of active turns that accepted the forwarded event.
pub async fn route_work_live_event(ch: &Channels, live: &WorkLiveEvent) -> usize {
    let Some(conv_space) = live.space() else {
        return 0;
    };
    let Some(hub_space_id) = conversations::space_of_conv(conv_space) else {
        return 0;
    };
    let turns = ch.live_turns().active_turns_for_space(hub_space_id);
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
            .forward_work_live_event(&bound, &turn_id, live)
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

/// Spawns [`run_v2_turn_router`] as a named managed Hub background task.
pub fn spawn_v2_turn_router(
    ch: Channels,
    events: mpsc::Receiver<Notification>,
) -> steve_runtime::Task {
    steve_runtime::spawn("channels.v2_turn_router", async move {
        run_v2_turn_router(ch, events).await;
    })
}
