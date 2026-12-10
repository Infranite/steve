//! Hub startup recovery for pending conversation scope turns and periodic 24-hour idle scope
//! expiration across workspaces (#1267).

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use steve_flow::Core;
use steve_store::StoreError;
use steve_store::channel_task_bindings;
use steve_store::conversation_scopes::{
    self, ScopeState, ScopeTaskKind, ScopeTaskStatus, TurnStatus,
};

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

/// Summary returned by [`reconcile_running_tasks`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TaskRecoveryReport {
    pub settled: usize,
    pub orphaned: usize,
}

/// Summary returned by [`expire_idle_scopes_once`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct IdleExpiryReport {
    pub expired: usize,
    pub ended_sessions: usize,
}

enum SessionProbe {
    AliveRunning,
    Idle,
    Dead,
}

fn probe_session(ch: &Channels, ws: &str, session_id: Option<&str>) -> ChannelResult<SessionProbe> {
    let Some(sid) = session_id else {
        return Ok(SessionProbe::Dead);
    };
    let Some(s) = ch.store().sessions().get(sid)? else {
        return Ok(SessionProbe::Dead);
    };
    if s.workspace_id != ws
        || s.item_id.is_some()
        || matches!(s.status.as_str(), "ended" | "failed" | "error")
    {
        return Ok(SessionProbe::Dead);
    }
    if s.status == "idle" {
        return Ok(SessionProbe::Idle);
    }
    Ok(SessionProbe::AliveRunning)
}

enum SweepMode<'a> {
    Startup,
    Reconcile(&'a Arc<ScopeRuntime>),
}

async fn sweep_pending_turns(
    rt: &ScopeRuntime,
    ch: &Channels,
    core: Arc<dyn Core>,
    now_ms: i64,
    mode: SweepMode<'_>,
) -> ChannelResult<RecoveryReport> {
    let dispatch_queued = matches!(mode, SweepMode::Startup);
    let is_reconcile = matches!(mode, SweepMode::Reconcile(_));
    let mut report = RecoveryReport::default();
    let mut runnable_scopes: BTreeSet<(String, String)> = BTreeSet::new();
    let mut idle_sessions: BTreeSet<(String, String)> = BTreeSet::new();
    let workspaces = ch.store().workspaces().ids()?;

    for ws in workspaces {
        let mut after: Option<(i64, String)> = None;
        let mut seen_ids: HashSet<String> = HashSet::new();
        loop {
            let cursor = after.as_ref().map(|(ts, id)| (*ts, id.as_str()));
            let mut batch = ch.store().read(|r| {
                conversation_scopes::list_pending_turns_in_workspace(
                    r,
                    &ws,
                    cursor,
                    SCOPE_LIST_PAGE_SIZE,
                )
            })?;
            let page_len = batch.len();
            if page_len == 0 {
                break;
            }
            after = batch.last().map(|t| (t.created_at, t.id.clone()));
            batch.sort_by(|a, b| {
                (a.generation, a.turn_seq, a.id.as_str()).cmp(&(
                    b.generation,
                    b.turn_seq,
                    b.id.as_str(),
                ))
            });
            for turn in batch {
                if !seen_ids.insert(turn.id.clone()) {
                    continue;
                }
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
                        let _ = rt.release_active_turn(&ws, &turn.scope_hash, &turn.id);
                        report.cancelled_stale += 1;
                        record_turn_terminal("cancelled", turn.created_at, now_ms);
                    }
                    continue;
                }
                let scope = scope.expect("checked above");
                match turn.status {
                    TurnStatus::Running => {
                        let scope = if is_reconcile {
                            {
                                let scope_lock = rt.scope_mutex(&ws, &scope.scope_hash);
                                let Ok(_guard) = scope_lock.try_lock() else {
                                    // Skip turns mid-claim while `dispatch_next_turn` registers the active slot.
                                    continue;
                                };
                                if rt.is_turn_dispatching(&ws, &scope.scope_hash, &turn.id)
                                    || rt.is_turn_settling(&turn.id)
                                {
                                    continue;
                                }
                            }
                            let Some(fresh) = ch
                                .store()
                                .read(|r| conversation_scopes::get(r, &ws, &turn.scope_hash))?
                            else {
                                continue;
                            };
                            if fresh.effective_state() != ScopeState::Open
                                || fresh.generation != turn.generation
                            {
                                continue;
                            }
                            fresh
                        } else {
                            scope
                        };
                        match probe_session(ch, &ws, scope.active_session_id.as_deref())? {
                            SessionProbe::Dead => {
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
                                    let _ =
                                        rt.release_active_turn(&ws, &scope.scope_hash, &turn.id);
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
                                runnable_scopes.insert((ws.clone(), scope.scope_hash));
                            }
                            SessionProbe::Idle => {
                                if let Some(sid) = scope.active_session_id {
                                    idle_sessions.insert((ws.clone(), sid));
                                }
                            }
                            SessionProbe::AliveRunning => {}
                        }
                    }
                    TurnStatus::Queued
                        if dispatch_queued && turn.generation == scope.generation =>
                    {
                        runnable_scopes.insert((ws.clone(), scope.scope_hash));
                    }
                    _ => {}
                }
            }
            if page_len < SCOPE_LIST_PAGE_SIZE as usize {
                break;
            }
        }
    }

    match mode {
        SweepMode::Startup => {
            for (ws, sid) in idle_sessions {
                if let Err(err) =
                    super::queue::on_session_event(rt, ch, core.clone(), &ws, &sid, now_ms).await
                {
                    tracing::warn!(
                        ws = %ws,
                        session_id = %sid,
                        "scope recovery idle session completion check failed: {err}"
                    );
                }
            }
        }
        SweepMode::Reconcile(rt_arc) => {
            for (ws, sid) in idle_sessions {
                rt_arc.dispatch_session_event_async(ch.clone(), core.clone(), ws, sid.into());
            }
        }
    }

    for (ws, scope_hash) in runnable_scopes {
        match dispatch_next_turn(rt, ch, core.clone(), &ws, &scope_hash, now_ms).await {
            Ok(DispatchStep::Dispatched { .. }) => {
                report.dispatched += 1;
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(
                    ws = %ws,
                    scope_hash = %scope_hash,
                    "scope recovery failed to dispatch next queued turn: {err}"
                );
            }
        }
    }
    Ok(report)
}

/// Reconciles `running` background `ScopeTaskKind::Item` tasks across all workspaces using
/// `(created_at, id)` keyset pagination, settling items that already reached a terminal phase
/// without a delivered `WorkEvent::Item` and marking tasks whose underlying item row vanished as
/// [`ScopeTaskStatus::Orphaned`].
pub async fn reconcile_running_tasks(
    rt: &ScopeRuntime,
    ch: &Channels,
    core: Arc<dyn Core>,
    now_ms: i64,
) -> ChannelResult<TaskRecoveryReport> {
    let mut report = TaskRecoveryReport::default();
    let workspaces = ch.store().workspaces().ids()?;
    for ws in workspaces {
        let mut after: Option<(i64, String)> = None;
        let mut seen_ids: HashSet<String> = HashSet::new();
        loop {
            let cursor = after.as_ref().map(|(ts, id)| (*ts, id.as_str()));
            let batch = ch.store().read(|r| {
                conversation_scopes::list_running_tasks_in_workspace_after(
                    r,
                    &ws,
                    cursor,
                    SCOPE_LIST_PAGE_SIZE,
                )
            })?;
            let page_len = batch.len();
            if page_len == 0 {
                break;
            }
            after = batch.last().map(|t| (t.created_at, t.id.clone()));
            for task in batch {
                if !seen_ids.insert(task.id.clone()) {
                    continue;
                }
                if task.task_kind == ScopeTaskKind::Research {
                    let missing_status = if task.result_delivered_at.is_some() {
                        ScopeTaskStatus::Completed
                    } else {
                        ScopeTaskStatus::Orphaned
                    };
                    let Some(sid) = task.session_id.as_deref() else {
                        let key = super::tasks::task_settling_key(&task.id);
                        let send_lock = rt.send_lock(&key);
                        let send_guard = send_lock.lock().await;
                        let Some(guard) = rt.try_begin_settling(&key) else {
                            continue;
                        };
                        let closed = match ch.store().write(|w| {
                            conversation_scopes::transition_task_status(
                                w,
                                &ws,
                                &task.id,
                                ScopeTaskStatus::Running,
                                missing_status,
                                None,
                                now_ms,
                            )
                        }) {
                            Ok(true) if missing_status == ScopeTaskStatus::Completed => {
                                rt.clear_turn_send_state(&key);
                                report.settled += 1;
                                true
                            }
                            Ok(true) => {
                                rt.clear_turn_send_state(&key);
                                report.orphaned += 1;
                                true
                            }
                            Ok(false) => false,
                            Err(err) => {
                                tracing::warn!(
                                    ws = %ws,
                                    task_id = %task.id,
                                    "failed to close session-less background research task: {err}"
                                );
                                false
                            }
                        };
                        drop(guard);
                        drop(send_guard);
                        if closed {
                            rt.notify_incoming(&ws, &task.scope_hash);
                        }
                        continue;
                    };
                    let session = match ch.store().sessions().get(sid) {
                        Ok(s) => s,
                        Err(err) => {
                            tracing::warn!(
                                ws = %ws,
                                task_id = %task.id,
                                session_id = sid,
                                "failed to query background research task session during recovery: {err}"
                            );
                            continue;
                        }
                    };
                    match session {
                        Some(s) if s.workspace_id == ws && s.item_id.is_none() => {
                            if matches!(s.status.as_str(), "idle" | "ended" | "failed" | "error") {
                                if let Err(err) = super::promote::settle_promoted_research_task(
                                    rt,
                                    ch,
                                    core.clone(),
                                    &ws,
                                    &task.id,
                                    sid,
                                    s.status.as_str(),
                                    now_ms,
                                )
                                .await
                                {
                                    tracing::warn!(
                                        ws = %ws,
                                        task_id = %task.id,
                                        session_id = sid,
                                        "failed to reconcile terminal background research task: {err}"
                                    );
                                    continue;
                                }
                                if ch
                                    .store()
                                    .read(|r| conversation_scopes::get_task(r, &ws, &task.id))
                                    .ok()
                                    .flatten()
                                    .is_some_and(|t| t.status != ScopeTaskStatus::Running)
                                {
                                    report.settled += 1;
                                }
                            }
                        }
                        _ => {
                            let key = super::tasks::task_settling_key(&task.id);
                            let send_lock = rt.send_lock(&key);
                            let send_guard = send_lock.lock().await;
                            let Some(guard) = rt.try_begin_settling(&key) else {
                                continue;
                            };
                            let closed = match ch.store().write(|w| {
                                conversation_scopes::transition_task_status(
                                    w,
                                    &ws,
                                    &task.id,
                                    ScopeTaskStatus::Running,
                                    missing_status,
                                    None,
                                    now_ms,
                                )
                            }) {
                                Ok(true) if missing_status == ScopeTaskStatus::Completed => {
                                    rt.clear_turn_send_state(&key);
                                    rt.clear_session_cursor(sid);
                                    report.settled += 1;
                                    true
                                }
                                Ok(true) => {
                                    rt.clear_turn_send_state(&key);
                                    rt.clear_session_cursor(sid);
                                    report.orphaned += 1;
                                    true
                                }
                                Ok(false) => false,
                                Err(err) => {
                                    tracing::warn!(
                                        ws = %ws,
                                        task_id = %task.id,
                                        session_id = sid,
                                        "failed to mark missing background research task orphaned: {err}"
                                    );
                                    false
                                }
                            };
                            drop(guard);
                            drop(send_guard);
                            if closed {
                                rt.notify_incoming(&ws, &task.scope_hash);
                            }
                        }
                    }
                    continue;
                }
                if task.task_kind != ScopeTaskKind::Item || task.result_delivered_at.is_some() {
                    continue;
                }
                let Some(item_id) = task.item_id.as_deref() else {
                    let key = super::tasks::task_settling_key(&task.id);
                    let Some(_guard) = rt.try_begin_settling(&key) else {
                        continue;
                    };
                    match ch.store().write(|w| {
                        conversation_scopes::transition_task_status(
                            w,
                            &ws,
                            &task.id,
                            ScopeTaskStatus::Running,
                            ScopeTaskStatus::Orphaned,
                            None,
                            now_ms,
                        )
                    }) {
                        Ok(true) => report.orphaned += 1,
                        Ok(false) => {}
                        Err(err) => tracing::warn!(
                            ws = %ws,
                            task_id = %task.id,
                            "failed to orphan item-less background task: {err}"
                        ),
                    }
                    continue;
                };
                let is_terminal = match core.item_info(&ws, item_id).await {
                    Ok(Some(info)) => Some(info.phase.eq_ignore_ascii_case("closed")),
                    Ok(None) => None,
                    Err(err) => {
                        tracing::warn!(
                            ws = %ws,
                            task_id = %task.id,
                            item_id,
                            "failed to query background task item info during recovery: {err}"
                        );
                        continue;
                    }
                };
                match is_terminal {
                    Some(true) => {
                        if let Err(err) = super::tasks::handle_item_event(
                            rt,
                            ch,
                            core.clone(),
                            &ws,
                            item_id,
                            now_ms,
                        )
                        .await
                        {
                            tracing::warn!(
                                ws = %ws,
                                task_id = %task.id,
                                item_id,
                                "failed to reconcile terminal background task: {err}"
                            );
                            continue;
                        }
                        if ch
                            .store()
                            .read(|r| conversation_scopes::get_task(r, &ws, &task.id))
                            .ok()
                            .flatten()
                            .is_some_and(|t| t.status != ScopeTaskStatus::Running)
                        {
                            report.settled += 1;
                        }
                    }
                    Some(false) => {}
                    None => {
                        let key = super::tasks::task_settling_key(&task.id);
                        let Some(_guard) = rt.try_begin_settling(&key) else {
                            continue;
                        };
                        match ch.store().write(|w| {
                            let changed = conversation_scopes::transition_task_status(
                                w,
                                &ws,
                                &task.id,
                                ScopeTaskStatus::Running,
                                ScopeTaskStatus::Orphaned,
                                None,
                                now_ms,
                            )?;
                            let _ = channel_task_bindings::deactivate(w, &ws, item_id, now_ms)?;
                            Ok::<_, StoreError>(changed)
                        }) {
                            Ok(true) => report.orphaned += 1,
                            Ok(false) => {}
                            Err(err) => tracing::warn!(
                                ws = %ws,
                                task_id = %task.id,
                                item_id,
                                "failed to mark missing background task orphaned: {err}"
                            ),
                        }
                    }
                }
            }
            if page_len < SCOPE_LIST_PAGE_SIZE as usize {
                break;
            }
        }
    }
    Ok(report)
}

/// Scans pending (`queued` / `running`) conversation scope turns workspace-by-workspace on startup
/// using `(created_at, id)` keyset pagination:
/// - Cancels turns whose generation lags `scope.generation` or whose scope is no longer `open`.
/// - Marks `running` turns without a live foreground session as `failed` (never replaying an
///   interrupted turn that may already have produced external side effects).
/// - Triggers completion checks for `running` turns whose session already returned to `idle`.
/// - Resumes current-generation `queued` scopes in deterministic `(generation, turn_seq, id)` order,
///   logging and continuing if any individual scope dispatch fails.
/// - Reconciles `running` background `Item` tasks via [`reconcile_running_tasks`].
pub async fn recover_on_startup(
    rt: &ScopeRuntime,
    ch: &Channels,
    core: Arc<dyn Core>,
    now_ms: i64,
) -> ChannelResult<RecoveryReport> {
    let report = sweep_pending_turns(rt, ch, core.clone(), now_ms, SweepMode::Startup).await?;
    if let Err(err) = reconcile_running_tasks(rt, ch, core, now_ms).await {
        tracing::warn!("scope startup background-task reconciliation failed: {err}");
    }
    Ok(report)
}

/// Periodic reconciliation sweep recovering any `running` scope turns whose session transitioned to
/// `idle` or a terminal failure state without a delivered `WorkEvent::Session` notification, along
/// with any `running` background `Item` tasks whose terminal event was missed.
pub(crate) async fn reconcile_running_turns(
    rt: &Arc<ScopeRuntime>,
    ch: &Channels,
    core: Arc<dyn Core>,
    now_ms: i64,
) -> ChannelResult<RecoveryReport> {
    let report =
        sweep_pending_turns(rt, ch, core.clone(), now_ms, SweepMode::Reconcile(rt)).await?;
    if let Err(err) = reconcile_running_tasks(rt, ch, core, now_ms).await {
        tracing::warn!("scope periodic background-task reconciliation failed: {err}");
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
                rt.clear_pending_task_summaries(&ws, &scope.scope_hash);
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
