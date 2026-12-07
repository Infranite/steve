//! Weekly background refresher for deterministic per-member private profile facts (#1208).

use std::time::Duration;

use steve_knowledge::profile::{profile_facts_stale_before, refresh_member_profile_facts};
use steve_store::profile::ProfileFacts;
use steve_types::PROFILE_FACTS_CHECK_INTERVAL_SECS;

use super::*;

/// Maximum member profiles refreshed per periodic sweep to bound lock hold and I/O burst.
pub const PROFILE_FACTS_BATCH_LIMIT: usize = 32;

install! { install(reg, cx) [db, mut jobs] => [db, jobs] {
    let no_resume = cx.cfg.diagnostic();
    let store = db.clone();
    jobs.push(Job::task("profile_facts_refresh", move || run(store, no_resume)));
}}

fn current_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn sweep_once(store: &steve_store::Store, now_ms: i64) {
    let Some(_permit) = store.try_activity("profile_facts_refresh") else {
        return;
    };
    let stale_before = profile_facts_stale_before(now_ms);
    let members = match store.read(|r| {
        ProfileFacts(r).list_stale_members(stale_before, PROFILE_FACTS_BATCH_LIMIT)
    }) {
        Ok(list) => list,
        Err(err) => {
            tracing::warn!("profile_facts_refresh list_stale_members failed: {err}");
            return;
        }
    };
    for (ws, user_id) in members {
        if let Err(err) = refresh_member_profile_facts(store, &ws, &user_id, now_ms) {
            tracing::warn!(
                workspace = ws,
                user = user_id,
                "profile_facts_refresh failed for member: {err}"
            );
        }
    }
}

async fn run(store: steve_store::Store, no_resume: bool) {
    if no_resume {
        std::future::pending::<()>().await;
        return;
    }
    let mut ticker = tokio::time::interval(Duration::from_secs(PROFILE_FACTS_CHECK_INTERVAL_SECS));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        let s = store.clone();
        let now_ms = current_epoch_ms();
        let _ = tokio::task::spawn_blocking(move || sweep_once(&s, now_ms)).await;
    }
}
