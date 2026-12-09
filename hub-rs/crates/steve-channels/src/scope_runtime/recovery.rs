//! Hub startup recovery for pending conversation scope turns and periodic 24-hour idle scope
//! expiration across workspaces (#1267).

use std::collections::BTreeSet;
use std::sync::Arc;

use steve_flow::Core;
use steve_store::StoreError;
use steve_store::conversation_scopes::{self, ScopeState, TurnStatus};

use super::queue::{DispatchStep, dispatch_next_turn};
use super::{
    SCOPE_IDLE_TIMEOUT_MS, SCOPE_LIST_PAGE_SIZE, ScopeRuntime, record_lifecycle,
    record_turn_terminal,
};
use crate::{ChannelResult, Channels};

/// Summary returned by [`recover_on_startup`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RecoveryReport {
    pub cancelled_stale: usize,
    pub failed_orphaned: usize,
    pub dispatched: usize,
}

/// Summary returned by [`expire_idle_scopes_once`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct IdleExpiryReport {
    pub expired: usize,
    pub ended_sessions: usize,
}

fn session_is_alive(ch: &Channels, ws: &str, session_id: Option<&str>) -> ChannelResult<bool> {
    let Some(sid) = session_id else {
        return Ok(false);
    };
    Ok(ch.store().sessions().get(sid)?.is_some_and(|s| {
        s.workspace_id == ws
            && s.item_id.is_none()
            && !matches!(s.status.as_str(), "ended" | "failed" | "error")
    }))
}

/// Scans pending (`queued` / `running`) conversation scope turns workspace-by-workspace on startup:
/// - Cancels turns whose generation lags `scope.generation` or whose scope is no longer `open`.
/// - Marks `running` turns without a live foreground session as `failed` (never replaying an
///   interrupted turn that may already have produced external side effects).
/// - Resumes current-generation `queued` scopes in deterministic `(generation, turn_seq, id)` order.
pub async fn recover_on_startup(
    rt: &ScopeRuntime,
    ch: &Channels,
    core: Arc<dyn Core>,
    now_ms: i64,
) -> ChannelResult<RecoveryReport> {
    let mut report = RecoveryReport::default();
    let mut runnable_scopes: BTreeSet<(String, String)> = BTreeSet::new();
    let workspaces = ch.store().workspaces().ids()?;

    for ws in workspaces {
        loop {
            let mut batch = ch.store().read(|r| {
                conversation_scopes::list_pending_turns_in_workspace(r, &ws, SCOPE_LIST_PAGE_SIZE)
            })?;
            if batch.is_empty() {
                break;
            }
            batch.sort_by(|a, b| {
                (a.generation, a.turn_seq, a.id.as_str()).cmp(&(
                    b.generation,
                    b.turn_seq,
                    b.id.as_str(),
                ))
            });
            let mut transitioned_any = false;
            for turn in batch {
                let scope = ch
                    .store()
                    .read(|r| conversation_scopes::get(r, &ws, &turn.scope_hash))?;
                let is_stale_or_closed = scope.as_ref().is_none_or(|s| {
                    s.effective_state() != ScopeState::Open || turn.generation < s.generation
                });
                if is_stale_or_closed {
                    let changed = ch.store().write(|w| {
                        conversation_scopes::transition_turn_status(
                            w,
                            &ws,
                            &turn.id,
                            turn.status,
                            turn.generation,
                            TurnStatus::Cancelled,
                            None,
                            Some(now_ms),
                        )
                    })?;
                    if changed {
                        transitioned_any = true;
                        report.cancelled_stale += 1;
                        record_turn_terminal("cancelled", turn.created_at, now_ms);
                    }
                    continue;
                }
                let scope = scope.expect("checked above");
                match turn.status {
                    TurnStatus::Running => {
                        if !session_is_alive(ch, &ws, scope.active_session_id.as_deref())? {
                            let changed = ch.store().write(|w| {
                                conversation_scopes::transition_turn_status(
                                    w,
                                    &ws,
                                    &turn.id,
                                    TurnStatus::Running,
                                    turn.generation,
                                    TurnStatus::Failed,
                                    None,
                                    Some(now_ms),
                                )
                            })?;
                            if changed {
                                transitioned_any = true;
                                report.failed_orphaned += 1;
                                record_turn_terminal("failed", turn.created_at, now_ms);
                            }
                            if let Some(dead_sid) = scope.active_session_id.as_deref() {
                                rt.clear_session_cursor(dead_sid);
                                let _ = ch.store().write(|w| {
                                    conversation_scopes::set_active_session_if_generation(
                                        w,
                                        &ws,
                                        &scope.scope_hash,
                                        scope.generation,
                                        None,
                                        now_ms,
                                    )
                                });
                            }
                        }
                    }
                    TurnStatus::Queued if turn.generation == scope.generation => {
                        runnable_scopes.insert((ws.clone(), scope.scope_hash));
                    }
                    _ => {}
                }
            }
            if !transitioned_any {
                break;
            }
        }
    }

    for (ws, scope_hash) in runnable_scopes {
        if matches!(
            dispatch_next_turn(rt, ch, core.clone(), &ws, &scope_hash, now_ms).await?,
            DispatchStep::Dispatched { .. }
        ) {
            report.dispatched += 1;
        }
    }
    Ok(report)
}

/// Expires open scopes inactive before `now_ms - SCOPE_IDLE_TIMEOUT_MS` across all workspaces via
/// CAS [`conversation_scopes::expire_scope_if_idle`], ending retired sessions outside DB
/// transactions and per-scope locks.
pub async fn expire_idle_scopes_once(
    rt: &ScopeRuntime,
    ch: &Channels,
    core: Arc<dyn Core>,
    now_ms: i64,
) -> ChannelResult<IdleExpiryReport> {
    let mut report = IdleExpiryReport::default();
    let cutoff = now_ms.saturating_sub(SCOPE_IDLE_TIMEOUT_MS);
    let workspaces = ch.store().workspaces().ids()?;

    for ws in workspaces {
        loop {
            let batch = ch.store().read(|r| {
                conversation_scopes::list_idle_open(r, &ws, cutoff, SCOPE_LIST_PAGE_SIZE)
            })?;
            if batch.is_empty() {
                break;
            }
            let mut expired_in_batch = 0usize;
            for scope in batch {
                let res = ch.store().write(|w| {
                    conversation_scopes::expire_scope_if_idle(
                        w,
                        &ws,
                        &scope.scope_hash,
                        cutoff,
                        now_ms,
                    )
                });
                let previous_session = match res {
                    Ok(Some(prev)) => prev,
                    Ok(None) | Err(StoreError::NotFound(_)) => continue,
                    Err(err) => return Err(err.into()),
                };
                expired_in_batch += 1;
                report.expired += 1;
                let _ = rt.cancel_active_turn_up_to(&ws, &scope.scope_hash, scope.generation);
                record_lifecycle(scope.scope_kind, "expire");
                if let Some(sid) = previous_session {
                    rt.clear_session_cursor(&sid);
                    if let Err(err) = core.end_scope_session(&ws, &sid).await {
                        tracing::warn!(
                            ws = %ws,
                            scope_hash = %scope.scope_hash,
                            session_id = %sid,
                            "failed to end expired scope session: {err}"
                        );
                    } else {
                        report.ended_sessions += 1;
                    }
                }
            }
            if expired_in_batch == 0 {
                break;
            }
        }
    }
    Ok(report)
}
