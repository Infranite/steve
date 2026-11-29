//! B5: work waiting for a device that stays away goes on elsewhere. A session bound to a remote
//! Node that has been offline for `STEVE_NODE_HANDOFF_MIN` minutes (default 30; `0`: never), with
//! messages waiting for it, is ended and its item continued in a new session, placed as any new
//! session is, with its conversation and the waiting messages ([`steve_core::Core::
//! hand_over_from_offline`]). Steve posts a notice. A device counts as away from when its link
//! closed, and never longer than this Hub has been up.

use std::sync::Arc;
use std::time::Duration;

use super::NodeService;

pub fn minutes(var: impl Fn(&str) -> Option<String>) -> i64 {
    var("STEVE_NODE_HANDOFF_MIN")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|m| *m >= 0)
        .unwrap_or(30)
}

/// Sessions to hand over now: (session, device name, minutes away).
pub fn due(
    store: &steve_store::Store,
    svc: &NodeService,
    minutes: i64,
    up_since: i64,
    now: i64,
) -> Vec<(String, String, i64)> {
    store
        .read(|r| steve_store::node_sessions::handover_candidates(r))
        .unwrap_or_default()
        .into_iter()
        .filter(|row| svc.registry.current(&row.node).is_none())
        .filter_map(|row| {
            let away = (now - row.last_seen.max(up_since)) / 60_000;
            (away >= minutes).then_some((row.session, row.name, away))
        })
        .collect()
}

pub fn task(svc: Arc<NodeService>, core: steve_core::Core, minutes: i64) -> steve_runtime::Task {
    if minutes == 0 {
        return steve_runtime::spawn("nodes.handover", async {});
    }
    let up_since = super::now();
    steve_runtime::every_after(
        "nodes.handover",
        Arc::new(steve_runtime::SystemClock),
        Duration::from_secs(60),
        steve_runtime::FirstRun::AfterPeriod,
        move || {
            let svc = svc.clone();
            let core = core.clone();
            async move {
                let (store, svc2, core2) = (svc.store.clone(), svc.clone(), core.clone());
                let moved = tokio::task::spawn_blocking(move || {
                    let mut moved = vec![];
                    for (sid, name, away) in due(&store, &svc2, minutes, up_since, super::now()) {
                        match core2.hand_over_from_offline(&sid, &name, away) {
                            Ok(Some(new)) => {
                                tracing::info!(session = %sid, new = %new, "device {name} away {away} min: handed over");
                                moved.push((sid, name, away));
                            }
                            Ok(None) => {}
                            Err(e) => tracing::error!(session = %sid, "handing over from {name}: {e}"),
                        }
                    }
                    moved
                })
                .await
                .unwrap_or_default();
                if moved.is_empty() {
                    return;
                }
                let store = svc.store.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    for (_, name, away) in moved {
                        let text = format!(
                            "Device “{name}” has been offline for {away} minutes; the messages waiting for it went on in a new session"
                        );
                        let params = serde_json::json!({
                            "name": name,
                            "minutes": away,
                        });
                        if let Err(e) = steve_store::notify::notify_with_code(
                            &store,
                            steve_store::WS,
                            "system",
                            "info",
                            &text,
                            "hub.node.handed_over",
                            &params,
                            None,
                        ) {
                            tracing::error!("hand-over notice: {e}");
                        }
                    }
                })
                .await;
            }
        },
    )
}

pub async fn run(svc: Arc<NodeService>, core: steve_core::Core, minutes: i64) {
    task(svc, core, minutes).await;
}
