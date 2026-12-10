//! Auto-backgrounding watcher and terminal settlement for foreground `research` turns promoted
//! into background `ScopeTaskKind::Research` tasks (#1276, part of #1262).
//!
//! Serializes foreground turn promotion with turn sending/settlement via the uniform lock order
//! `send_lock(turn_id)` -> `try_begin_settling(turn_id)`, and serializes promoted research task
//! terminal settlement with `scope_send_for_promoted_task` and `/task stop` via
//! `send_lock(task_key)` -> `try_begin_settling(task_key)`.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use steve_flow::Core;
use steve_store::channel_task_bindings::TaskStage;
use steve_store::conversation_scopes::{
    self, PromoteTurnOutcome, ScopeState, ScopeTask, ScopeTaskKind, ScopeTaskStatus, TurnStatus,
};
use steve_types::DEFAULT_MAX_BACKGROUND_TASKS_PER_SCOPE;
use tokio::sync::Notify;

use super::disclosure::{self, DisclosureDecision};
use super::queue::{
    TranscriptExtraction, deliver_scope_notice, dispatch_next_turn, extract_assistant_text_since,
};
use super::tasks::{
    ChunkSendError, MAX_DERIVED_TASK_TITLE_CHARS, MAX_REINJECT_BRIEF_CHARS,
    format_task_terminal_message, persist_scope_draft, resolve_message_requester,
    send_chunked_scope_message, task_settling_key, truncate_chars,
};
use super::{
    ActiveTurnSlot, SCOPE_LIST_PAGE_SIZE, ScopeRuntime, load_scope_surface_target, record_route,
};
use crate::deliver::operation_message_id;
use crate::reactions::Finish;
use crate::{ChannelResult, Channels};

const EMPTY_RESEARCH_RESULT_ZH: &str = "后台调研未生成可交付结果，请稍后重试。";
const INTERRUPTED_RESEARCH_RESULT_ZH: &str = "后台调研执行中断，请稍后重试。";

/// Queues a quoted single-line completion summary for re-injection into the foreground scope
/// session if the scope is still `Open` at `task.generation`.
pub(super) fn queue_promoted_task_summary_if_same_gen(
    rt: &ScopeRuntime,
    ch: &Channels,
    ws: &str,
    task: &ScopeTask,
    status_word: &str,
    summary_text: &str,
) -> ChannelResult<()> {
    let latest_scope = ch
        .store()
        .read(|r| conversation_scopes::get(r, ws, &task.scope_hash))?;
    if let Some(live) = latest_scope
        && live.effective_state() == ScopeState::Open
        && live.generation == task.generation
    {
        let brief = truncate_chars(
            if summary_text.trim().is_empty() {
                task.title.as_str()
            } else {
                summary_text
            },
            MAX_REINJECT_BRIEF_CHARS,
        );
        let quoted_brief = steve_modules::outbound::quote_untrusted(&brief);
        let entry = format!(
            "- [background task {} {}] {}",
            task.ref_code, status_word, quoted_brief
        );
        rt.push_pending_task_summary(ws, &task.scope_hash, task.generation, entry);
    }
    Ok(())
}

enum PromoteStep {
    Done,
    CapExceeded,
}

fn has_queued_turn_in_generation(
    ch: &Channels,
    ws: &str,
    scope_hash: &str,
    generation: i64,
) -> bool {
    ch.store()
        .read(|r| {
            conversation_scopes::list_turns_by_scope_status(
                r,
                ws,
                scope_hash,
                TurnStatus::Queued,
                Some(generation),
                1,
            )
        })
        .map(|rows| !rows.is_empty())
        .unwrap_or(false)
}

fn derive_research_title(raw_text: &str) -> String {
    let first_line = raw_text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(raw_text.trim());
    truncate_chars(first_line, MAX_DERIVED_TASK_TITLE_CHARS)
}

/// Spawns the auto-backgrounding watcher for a foreground `TurnRouteKind::Research` turn using the
/// runtime's configured delay ([`steve_types::AUTO_BACKGROUND_RESEARCH_MS`] in production).
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_research_promote_watcher(
    rt: Arc<ScopeRuntime>,
    ch: Channels,
    core: Arc<dyn Core>,
    ws: String,
    scope_hash: String,
    slot: ActiveTurnSlot,
    raw_text: String,
    incoming_notify: Arc<Notify>,
) {
    let delay = rt.research_promote_delay();
    spawn_research_promote_watcher_after(
        rt,
        ch,
        core,
        ws,
        scope_hash,
        slot,
        raw_text,
        incoming_notify,
        delay,
    );
}

/// Variant of [`spawn_research_promote_watcher`] taking an explicit timeout duration.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_research_promote_watcher_after(
    rt: Arc<ScopeRuntime>,
    ch: Channels,
    core: Arc<dyn Core>,
    ws: String,
    scope_hash: String,
    slot: ActiveTurnSlot,
    raw_text: String,
    incoming_notify: Arc<Notify>,
    delay: Duration,
) {
    let title = derive_research_title(&raw_text);
    let deadline = tokio::time::Instant::now() + delay;
    tokio::spawn(async move {
        let mut timer = std::pin::pin!(tokio::time::sleep_until(deadline));
        let mut wait_for_incoming_only = false;
        let mut check_now = has_queued_turn_in_generation(&ch, &ws, &scope_hash, slot.generation);
        loop {
            if slot.cancel.is_cancelled() || slot.done.is_cancelled() {
                return;
            }
            if !check_now {
                if wait_for_incoming_only {
                    tokio::select! {
                        biased;
                        _ = slot.cancel.cancelled() => return,
                        _ = slot.done.cancelled() => return,
                        _ = incoming_notify.notified() => {}
                    }
                } else {
                    tokio::select! {
                        biased;
                        _ = slot.cancel.cancelled() => return,
                        _ = slot.done.cancelled() => return,
                        _ = incoming_notify.notified() => {}
                        _ = &mut timer => {}
                    }
                }
            }
            check_now = false;
            while slot.dispatching.load(Ordering::SeqCst) {
                let mut notified = std::pin::pin!(slot.dispatch_done.notified());
                notified.as_mut().enable();
                if !slot.dispatching.load(Ordering::SeqCst) {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = slot.cancel.cancelled() => return,
                    _ = slot.done.cancelled() => return,
                    _ = &mut notified => {}
                }
            }
            if slot.cancel.is_cancelled() || slot.done.is_cancelled() {
                return;
            }
            match try_promote_once(&rt, &ch, &core, &ws, &scope_hash, &slot, &title).await {
                PromoteStep::Done => return,
                PromoteStep::CapExceeded => {
                    // Wait for a subsequent incoming notification instead of spinning while full.
                    wait_for_incoming_only = true;
                }
            }
        }
    });
}

async fn try_promote_once(
    rt: &Arc<ScopeRuntime>,
    ch: &Channels,
    core: &Arc<dyn Core>,
    ws: &str,
    scope_hash: &str,
    slot: &ActiveTurnSlot,
    title: &str,
) -> PromoteStep {
    if rt.is_turn_settling(&slot.turn_id) {
        return PromoteStep::Done;
    }
    let send_guard = rt.send_lock(&slot.turn_id).lock_owned().await;
    let Some(settling_guard) = rt.try_begin_settling(&slot.turn_id) else {
        return PromoteStep::Done;
    };
    if slot.cancel.is_cancelled() || slot.done.is_cancelled() {
        return PromoteStep::Done;
    }
    let loaded = match ch.store().read(|r| -> steve_store::Result<_> {
        Ok((
            conversation_scopes::get(r, ws, scope_hash)?,
            conversation_scopes::get_turn(r, ws, &slot.turn_id)?,
        ))
    }) {
        Ok((Some(scope), Some(turn))) => (scope, turn),
        Ok(_) => return PromoteStep::Done,
        Err(err) => {
            tracing::warn!(
                ws,
                scope_hash,
                turn_id = %slot.turn_id,
                "failed to reload scope turn before auto-promotion: {err}"
            );
            return PromoteStep::Done;
        }
    };
    let (scope, turn) = loaded;
    if scope.effective_state() != ScopeState::Open
        || scope.generation != slot.generation
        || turn.generation != slot.generation
        || turn.status != TurnStatus::Running
        || turn.final_sent
    {
        return PromoteStep::Done;
    }
    let should_notify_transition = turn.sent_message_count == 0;
    let now_ms = ch.now();
    let ref_code = conversation_scopes::new_ref_code();
    let promoted = ch.store().write(|w| {
        conversation_scopes::promote_running_turn_to_research_task(
            w,
            ws,
            scope_hash,
            &slot.turn_id,
            slot.generation,
            &ref_code,
            title,
            DEFAULT_MAX_BACKGROUND_TASKS_PER_SCOPE,
            now_ms,
        )
    });
    let (task, session_id) = match promoted {
        Ok(PromoteTurnOutcome::Promoted { task, session_id }) => (task, session_id),
        Ok(PromoteTurnOutcome::CapExceeded) => {
            drop(settling_guard);
            drop(send_guard);
            return PromoteStep::CapExceeded;
        }
        Ok(
            PromoteTurnOutcome::NotRunning
            | PromoteTurnOutcome::StaleGeneration
            | PromoteTurnOutcome::ScopeNotOpen,
        ) => {
            return PromoteStep::Done;
        }
        Err(err) => {
            tracing::warn!(
                ws,
                scope_hash,
                turn_id = %slot.turn_id,
                "failed to promote running research turn: {err}"
            );
            return PromoteStep::Done;
        }
    };

    let _ = rt.release_active_turn(ws, scope_hash, &slot.turn_id);
    rt.clear_turn_send_state(&slot.turn_id);
    drop(settling_guard);
    drop(send_guard);

    if should_notify_transition && let Some(connection_id) = scope.connection_id.as_deref() {
        let ext = load_scope_surface_target(ch, ws, &scope, &turn.trigger_message_id)
            .ok()
            .flatten()
            .and_then(|(_, trigger_ext, _)| trigger_ext)
            .or_else(|| turn.trigger_external_id.clone())
            .unwrap_or_default();
        let notice = format!(
            "这项调研已转入后台继续进行（`{}`），完成后我会在这里回复你。",
            task.ref_code
        );
        let idempotency_key = format!("scope_turn:{}:promoted", turn.id);
        let _ = deliver_scope_notice(
            ch,
            ws,
            connection_id,
            &scope.container_id,
            &scope,
            &turn.trigger_message_id,
            &ext,
            None,
            &idempotency_key,
            &notice,
            now_ms,
        )
        .await;
    }

    record_route("research", "promoted");

    // If the promoted session became terminal concurrently while handing ownership from the
    // foreground slot to `conversation_scope_tasks`, schedule background task settlement now.
    let already_terminal = ch
        .store()
        .sessions()
        .get(&session_id)
        .ok()
        .flatten()
        .is_some_and(|s| matches!(s.status.as_str(), "idle" | "ended" | "failed" | "error"));
    if already_terminal {
        rt.dispatch_session_event_async(
            ch.clone(),
            core.clone(),
            ws.to_string(),
            session_id.into(),
        );
    }

    if let Err(err) = dispatch_next_turn(rt, ch, core.clone(), ws, scope_hash, now_ms).await {
        tracing::warn!(
            ws,
            scope_hash,
            task_id = %task.id,
            "failed to dispatch next queued turn after promoting research turn: {err}"
        );
    }
    PromoteStep::Done
}

/// Settles a promoted background `ScopeTaskKind::Research` task once its session transitions to
/// `idle`, `ended`, `failed`, or `error`. Strictly preserves the task-level lock order
/// `send_lock(task_key)` -> `try_begin_settling(task_key)` and releases both guards before ending
/// the session or appending the terminal IM reaction.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn settle_promoted_research_task(
    rt: &ScopeRuntime,
    ch: &Channels,
    core: Arc<dyn Core>,
    ws: &str,
    task_id: &str,
    session_id: &str,
    session_status: &str,
    now_ms: i64,
) -> ChannelResult<()> {
    let task_key = task_settling_key(task_id);
    if rt.is_turn_settling(&task_key) {
        return Ok(());
    }
    let send_guard = rt.send_lock(&task_key).lock_owned().await;
    let Some(settling_guard) = rt.try_begin_settling(&task_key) else {
        return Ok(());
    };

    let Some(task) = ch
        .store()
        .read(|r| conversation_scopes::get_task(r, ws, task_id))?
    else {
        return Ok(());
    };
    if task.task_kind != ScopeTaskKind::Research || task.status != ScopeTaskStatus::Running {
        return Ok(());
    }
    let Some(scope) = ch
        .store()
        .read(|r| conversation_scopes::get(r, ws, &task.scope_hash))?
    else {
        return Ok(());
    };

    if task.result_delivered_at.is_some() {
        let draft_msg_id = operation_message_id(ws, &format!("scope_task:{}:draft", task.id));
        let (was_drafted, is_human, conn_matches) = ch.store().read(|r| {
            let drafted =
                steve_store::channel_message_repo::outbound::approval(r, ws, &draft_msg_id)?
                    .is_some();
            let (_, human) = resolve_message_requester(r, ws, &task.trigger_message_id)?;
            let matches_conn = scope.connection_id.as_deref().is_some_and(|cid| {
                steve_store::channel_spaces::rows::get_in_workspace(r, ws, &scope.container_id)
                    .ok()
                    .flatten()
                    .is_some_and(|sp| sp.connection_id == cid)
            });
            Ok::<_, crate::ChannelError>((drafted, human, matches_conn))
        })?;
        let won_cas = ch.store().write(|w| {
            conversation_scopes::transition_task_status(
                w,
                ws,
                &task.id,
                ScopeTaskStatus::Running,
                ScopeTaskStatus::Completed,
                None,
                now_ms,
            )
        })?;
        rt.clear_turn_send_state(&task_key);
        rt.clear_session_cursor(session_id);
        drop(settling_guard);
        drop(send_guard);
        if won_cas {
            rt.notify_incoming(ws, &task.scope_hash);
        }
        if won_cas && !was_drafted && is_human && conn_matches {
            ch.react_append_finish(&task.trigger_message_id, Finish::Done)
                .await;
        }
        if let Err(err) = core.end_scope_session(ws, session_id).await {
            tracing::warn!(
                ws,
                task_id = %task.id,
                session_id,
                "failed to end delivered promoted research session: {err}"
            );
        }
        return Ok(());
    }

    let (stage, target_status, finish_reaction, status_word, raw_body) = if session_status == "idle"
    {
        let cold_restart_turn = ch.store().read(|r| {
            let turns = conversation_scopes::list_turns_by_trigger_message(
                r,
                ws,
                &task.trigger_message_id,
                SCOPE_LIST_PAGE_SIZE,
            )?;
            Ok::<_, steve_store::StoreError>(
                turns
                    .iter()
                    .find(|t| {
                        t.scope_hash == task.scope_hash
                            && t.generation == task.generation
                            && t.status == TurnStatus::Promoted
                    })
                    .cloned()
                    .or_else(|| {
                        turns.into_iter().find(|t| {
                            t.scope_hash == task.scope_hash && t.generation == task.generation
                        })
                    }),
            )
        })?;
        match extract_assistant_text_since(
            rt,
            ch,
            ws,
            &scope,
            cold_restart_turn.as_ref(),
            session_id,
        )? {
            (TranscriptExtraction::AwaitingTurnEvents, _) => return Ok(()),
            (TranscriptExtraction::Reply(reply), _) => (
                TaskStage::Completed,
                ScopeTaskStatus::Completed,
                Finish::Done,
                "completed",
                reply,
            ),
            (TranscriptExtraction::Empty, _) => (
                TaskStage::Failed,
                ScopeTaskStatus::Failed,
                Finish::Failed,
                "failed",
                EMPTY_RESEARCH_RESULT_ZH.to_string(),
            ),
        }
    } else {
        (
            TaskStage::Failed,
            ScopeTaskStatus::Failed,
            Finish::Failed,
            "failed",
            INTERRUPTED_RESEARCH_RESULT_ZH.to_string(),
        )
    };

    let Some(connection_id) = scope.connection_id.as_deref() else {
        return Ok(());
    };
    let Some((space, trigger_ext, audience_said)) =
        load_scope_surface_target(ch, ws, &scope, &task.trigger_message_id)?
    else {
        return Ok(());
    };
    let (requester_mention, is_human_requester) = ch
        .store()
        .read(|r| resolve_message_requester(r, ws, &task.trigger_message_id))?;
    let effective_ext = trigger_ext.or_else(|| task.trigger_external_id.clone());
    let candidate_text =
        format_task_terminal_message(&task.ref_code, &task.title, stage, &raw_body);

    let verdict = disclosure::check_effective_task_disclosure(
        ch,
        ws,
        connection_id,
        &space.id,
        &scope.scope_hash,
        &task.id,
        &candidate_text,
        audience_said,
        now_ms,
    )
    .await;

    let draft_op_id = format!("scope_task:{}:draft", task.id);
    let mut drafted = false;
    match verdict {
        DisclosureDecision::AbortStaleGeneration => return Ok(()),
        DisclosureDecision::Draft { reason } => {
            tracing::info!(
                ws,
                task_id = %task.id,
                reason,
                "promoted research terminal reply diverted to approval draft"
            );
            let _ = persist_scope_draft(
                ch,
                ws,
                connection_id,
                &space,
                &scope,
                &task.trigger_message_id,
                effective_ext,
                &draft_op_id,
                &candidate_text,
                now_ms,
            )?;
            drafted = true;
        }
        DisclosureDecision::Allow => {
            let still_deliverable = ch.store().read(|r| -> steve_store::Result<bool> {
                let Some(live_scope) = conversation_scopes::get(r, ws, &task.scope_hash)? else {
                    return Ok(false);
                };
                let Some(live_task) = conversation_scopes::get_task(r, ws, &task.id)? else {
                    return Ok(false);
                };
                Ok(live_scope.effective_state() == ScopeState::Open
                    && live_task.status == ScopeTaskStatus::Running
                    && live_task.result_delivered_at.is_none())
            })?;
            if !still_deliverable {
                return Ok(());
            }
            let idempotency_base = format!("scope_task:{}:terminal", task.id);
            match send_chunked_scope_message(
                ch,
                ws,
                connection_id,
                &space,
                &scope,
                &task.trigger_message_id,
                effective_ext.as_deref(),
                None,
                requester_mention.as_ref(),
                &idempotency_base,
                &candidate_text,
                now_ms,
            )
            .await
            {
                Ok(_) => {}
                Err(
                    ref err @ (ChunkSendError::DriverUnavailable
                    | ChunkSendError::WriteGateBlocked(_)),
                ) => {
                    tracing::warn!(
                        ws,
                        task_id = %task.id,
                        reason = ?err,
                        "promoted research terminal delivery diverted to approval draft"
                    );
                    let _ = persist_scope_draft(
                        ch,
                        ws,
                        connection_id,
                        &space,
                        &scope,
                        &task.trigger_message_id,
                        effective_ext,
                        &draft_op_id,
                        &candidate_text,
                        now_ms,
                    )?;
                    drafted = true;
                }
                Err(ChunkSendError::SendFailed(err)) => {
                    tracing::warn!(
                        ws,
                        task_id = %task.id,
                        "promoted research terminal delivery failed transiently; leaving running for retry: {err}"
                    );
                    return Ok(());
                }
            }
        }
    }

    let won_cas = ch.store().write(|w| {
        conversation_scopes::transition_task_status(
            w,
            ws,
            &task.id,
            ScopeTaskStatus::Running,
            target_status,
            Some(now_ms),
            now_ms,
        )
    })?;
    rt.clear_turn_send_state(&task_key);
    rt.clear_session_cursor(session_id);
    if won_cas && !drafted {
        queue_promoted_task_summary_if_same_gen(rt, ch, ws, &task, status_word, &raw_body)?;
    }
    let conn_matches = space.connection_id == connection_id;
    drop(settling_guard);
    drop(send_guard);
    if won_cas {
        rt.notify_incoming(ws, &task.scope_hash);
    }

    if won_cas && !drafted && is_human_requester && conn_matches {
        ch.react_append_finish(&task.trigger_message_id, finish_reaction)
            .await;
    }
    if let Err(err) = core.end_scope_session(ws, session_id).await {
        tracing::warn!(
            ws,
            task_id = %task.id,
            session_id,
            "failed to end settled promoted research session: {err}"
        );
    }
    Ok(())
}

/// Silently cancels every `running` promoted background `research` task on `(ws, scope_hash)`
/// (`result_delivered_at = None`, zero outbound IM traffic) and ends each task's session strictly
/// outside per-scope mutexes, task send/settling guards, and DB transactions (G10).
pub(crate) async fn cancel_running_research_tasks_silently(
    rt: &ScopeRuntime,
    ch: &Channels,
    core: Arc<dyn Core>,
    ws: &str,
    scope_hash: &str,
    now_ms: i64,
) -> ChannelResult<usize> {
    let tasks = ch.store().read(|r| {
        conversation_scopes::list_tasks_by_scope_status(
            r,
            ws,
            scope_hash,
            ScopeTaskStatus::Running,
            SCOPE_LIST_PAGE_SIZE,
        )
    })?;
    let mut sessions_to_end = Vec::new();
    let mut cancelled = 0usize;
    for task in tasks
        .into_iter()
        .filter(|t| t.task_kind == ScopeTaskKind::Research)
    {
        let task_key = task_settling_key(&task.id);
        let send_guard = rt.send_lock(&task_key).lock_owned().await;
        let Some(settling_guard) = rt.try_begin_settling(&task_key) else {
            drop(send_guard);
            continue;
        };
        let changed = ch.store().write(|w| {
            conversation_scopes::transition_task_status(
                w,
                ws,
                &task.id,
                ScopeTaskStatus::Running,
                ScopeTaskStatus::Cancelled,
                None,
                now_ms,
            )
        })?;
        if changed {
            cancelled += 1;
            rt.clear_turn_send_state(&task_key);
            if let Some(sid) = task.session_id {
                sessions_to_end.push((task.id, sid));
            }
        }
        drop(settling_guard);
        drop(send_guard);
    }
    for (task_id, sid) in sessions_to_end {
        rt.clear_session_cursor(&sid);
        if let Err(err) = core.end_scope_session(ws, &sid).await {
            tracing::warn!(
                ws,
                scope_hash,
                task_id,
                session_id = %sid,
                "failed to end cancelled promoted research session after audience widening: {err}"
            );
        }
    }
    Ok(cancelled)
}
