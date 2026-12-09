//! Deterministic intake only. The ordinary digest schedule consumes packets through tools.
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};
use std::time::Duration;

use steve_modules::Modules;
use steve_runtime::{
    due::{DueError, DueSource, due_loop},
    policy::{Backoff, Jitter},
};
use tokio::sync::Notify;

/// Deterministic window-cutting cadence over already-stored messages (no model or harness calls).
pub const INTAKE_INTERVAL: Duration = Duration::from_secs(60);
/// Hourly cadence for low act-rate `attention_type_review` evaluation and retention pruning of
/// `attention_candidates_log` past the 14-day review window.
pub const ATTENTION_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60 * 60);
const RETRY_BASE: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(60);

struct DigestIntakeSource {
    modules: Modules,
    next_at: AtomicI64,
    next_attention_at: AtomicI64,
}

/// Evaluates 14-day act rates for every owner of `ws` (opening at most one
/// `attention_type_review` card per low-signal candidate type within its cooldown window) and
/// prunes historical `attention_candidates_log` rows past `CANDIDATE_LOG_RETENTION_MS`.
/// Returns `(opened_review_cards, pruned_log_rows)`.
pub fn run_attention_maintenance(
    m: &Modules,
    ws: &str,
    now: i64,
) -> steve_modules::ApiResult<(usize, u64)> {
    let cutoff = now.saturating_sub(steve_store::attention_intake::CANDIDATE_LOG_RETENTION_MS);
    let owners = m.store.read(|r| steve_store::Members::new(r).owners(ws))?;
    let mut opened = 0usize;
    for owner in owners {
        match m.store.write(|w| {
            steve_modules::attention::evaluate_attention_act_rates(w, &m.registry, ws, &owner, now)
        }) {
            Ok(cards) => opened += cards.len(),
            Err(e) => {
                tracing::warn!(workspace = %ws, owner = %owner, "attention act-rate evaluation: {e}");
            }
        }
    }
    let pruned = match m.store.write(|w| {
        steve_store::attention_intake::prune_candidate_log(
            w,
            ws,
            cutoff,
            steve_store::attention_intake::CANDIDATE_LOG_PRUNE_BATCH,
        )
    }) {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!(workspace = %ws, "attention candidate log prune: {e}");
            0
        }
    };
    Ok((opened, pruned))
}

impl DueSource for DigestIntakeSource {
    fn name(&self) -> &'static str {
        "digest.intake"
    }

    async fn next_due(&self) -> Result<Option<i64>, DueError> {
        Ok(Some(self.next_at.load(Ordering::Relaxed)))
    }

    async fn run_due(&self, now: i64) -> Result<(), DueError> {
        let m = self.modules.clone();
        let run_attention = now >= self.next_attention_at.load(Ordering::Relaxed);
        let result = tokio::task::spawn_blocking(move || {
            for ws in m.store.workspaces().all()? {
                if let Err(e) = crate::window::tick(&m.store, &ws.id, now) {
                    tracing::warn!(workspace = %ws.id, "digest intake: {e}");
                }
                if run_attention && let Err(e) = run_attention_maintenance(&m, &ws.id, now) {
                    tracing::warn!(workspace = %ws.id, "attention maintenance: {e}");
                }
            }
            Ok::<_, steve_store::StoreError>(())
        })
        .await;
        let workspaces_ok = match result {
            Ok(Ok(())) => true,
            Ok(Err(e)) => {
                tracing::warn!("digest intake: {e}");
                false
            }
            Err(e) => {
                tracing::warn!("digest intake task: {e}");
                false
            }
        };
        if run_attention && workspaces_ok {
            self.next_attention_at.store(
                now.saturating_add(ATTENTION_MAINTENANCE_INTERVAL.as_millis() as i64),
                Ordering::Relaxed,
            );
        }
        self.next_at.store(
            now.saturating_add(INTAKE_INTERVAL.as_millis() as i64),
            Ordering::Relaxed,
        );
        Ok(())
    }
}

/// Cut windows from already stored messages once a minute via [`due_loop`]. No history fetch,
/// model or harness call.
pub fn task(m: Modules) -> steve_runtime::Task {
    let clock = m.clock.clone();
    let first_at = clock.now();
    let source = Arc::new(DigestIntakeSource {
        modules: m,
        next_at: AtomicI64::new(first_at),
        next_attention_at: AtomicI64::new(first_at),
    });
    let backoff = Backoff {
        base: RETRY_BASE,
        max: RETRY_MAX,
        factor: 2,
        jitter: Jitter::Equal,
        attempts: None,
        reset_after: None,
    };
    steve_runtime::spawn(
        "digest.intake",
        due_loop(source, clock, Arc::new(Notify::new()), backoff),
    )
}

/// Cut windows from already stored messages once a minute. No history fetch, model or harness call.
pub async fn run(m: Modules) {
    task(m).await;
}
