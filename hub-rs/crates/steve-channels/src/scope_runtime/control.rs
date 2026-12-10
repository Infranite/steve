//! DB-first atomic `/new` and `/clear` resets and membership-change tool-scope tightening (#1267).
//!
//! Generation bumps commit first via [`conversation_scopes::reset_generation`] under its Level-2
//! row lock. Waiting for an in-flight turn to drain (bounded by [`SCOPE_RESET_DRAIN_TIMEOUT`]) and
//! invoking [`Core::end_scope_session`] always happen strictly outside DB transactions and outside
//! every per-scope mutex.

use std::collections::HashSet;
use std::sync::Arc;

use steve_flow::Core;
use steve_store::StoreError;
use steve_store::channel_spaces::rows as space_rows;
use steve_store::conversation_scopes::{
    self, ConversationScope, OpenScope, ResetGeneration, ResetGenerationOutcome, ScopeState,
    ScopeTask, ScopeTaskStatus, TurnStatus,
};
use steve_types::{CommandToolScope, ScopeSurface, mutation_hash};

use super::resolve::{
    ScopeControlCommand, ScopeControlInput, resolve_live_target_scope, tool_scope_requires_reset,
};
use super::{
    LABEL_SCOPE_RESET, LABEL_SCOPE_RESET_DEDUP, LABEL_SCOPE_RESET_FAILED,
    LABEL_SCOPE_SKIPPED_MERGE_ERROR, MAX_RESET_CONFLICT_RETRIES, MAX_SCOPE_MERGE_REDIRECT_RETRIES,
    SCOPE_LIST_PAGE_SIZE, SCOPE_RESET_DRAIN_TIMEOUT, ScopeRuntime, new_uuid_v4_lower,
    record_lifecycle, record_turn_terminal, scope_mutation_key,
};
use crate::respond::{By, Response};
use crate::rules::Act;
use crate::{ChannelResult, Channels};

/// Outcome of executing an atomic generation reset on a persistent conversation scope.
#[derive(Debug, Clone)]
pub enum ResetOutcome {
    /// Generation advanced cleanly; prior session has been drained (bounded) and asked to end.
    Reset {
        scope: ConversationScope,
        previous_generation: i64,
        previous_session_id: Option<String>,
        running_tasks: Vec<ScopeTask>,
        confirmation_text: String,
    },
    /// Replay absorbed idempotently via `conversation_scope_mutations`.
    Duplicate { scope: ConversationScope },
    /// Target scope's merge chain contains a cycle, exceeds `MAX_SCOPE_MERGE_HOPS`, or is broken.
    UnresolvableMerge,
}

/// Formats the concise user-facing reset reply, listing any preserved running background tasks by
/// their 12-character `ref_code` and `title`.
pub fn format_reset_confirmation(
    command: ScopeControlCommand,
    running_tasks: &[ScopeTask],
) -> String {
    let mut text = format!("已执行 {}，已开启新一轮干净对话上下文。", command.as_str());
    if !running_tasks.is_empty() {
        text.push_str("\n以下后台任务仍在继续运行（未受影响）：");
        for task in running_tasks {
            text.push_str("\n- ");
            text.push_str(&task.ref_code);
            let title = task.title.trim();
            if !title.is_empty() {
                text.push(' ');
                text.push_str(title);
            }
        }
    }
    text
}

/// Atomically bumps generation for `initial_scope_hash` keyed by `mutation_key`, resolving
/// concurrent `Merged` rejections strictly by re-reading `effective_state()` (never substring
/// matching error messages), and drains + ends the retired session outside DB transactions and
/// per-scope locks.
#[allow(clippy::too_many_arguments)]
pub async fn execute_reset(
    rt: &ScopeRuntime,
    ch: &Channels,
    core: Arc<dyn Core>,
    ws: &str,
    initial_scope_hash: &str,
    mutation_key: &str,
    command: ScopeControlCommand,
    now_ms: i64,
) -> ChannelResult<ResetOutcome> {
    execute_reset_with_tool_scope(
        rt,
        ch,
        core,
        ws,
        initial_scope_hash,
        mutation_key,
        command,
        None,
        now_ms,
    )
    .await
}

/// Variant of [`execute_reset`] that atomically persists `tool_scope_update` inside the same
/// Level-2 locked generation-reset transaction when `Some(...)` is supplied.
#[allow(clippy::too_many_arguments)]
pub async fn execute_reset_with_tool_scope(
    rt: &ScopeRuntime,
    ch: &Channels,
    core: Arc<dyn Core>,
    ws: &str,
    initial_scope_hash: &str,
    mutation_key: &str,
    command: ScopeControlCommand,
    tool_scope_update: Option<Option<&CommandToolScope>>,
    now_ms: i64,
) -> ChannelResult<ResetOutcome> {
    let mut target_hash = initial_scope_hash.to_string();
    let mut merge_redirects = 0usize;
    let mut conflict_retries = 0usize;

    let committed = loop {
        let mh = mutation_hash(&target_hash, mutation_key)
            .map_err(|e| steve_modules::ApiError::invalid(e.to_string()))?;
        let suffix_tail = new_uuid_v4_lower();
        let res = ch.store().write(|w| {
            let req = ResetGeneration {
                scope_hash: &target_hash,
                mutation_hash: &mh,
                suffix_tail: &suffix_tail,
                now_ms,
            };
            match tool_scope_update {
                Some(ts_opt) => {
                    conversation_scopes::tighten_and_reset_generation(w, ws, &req, ts_opt)
                }
                None => conversation_scopes::reset_generation(w, ws, &req),
            }
        });
        match res {
            Ok(outcome) => break outcome,
            Err(StoreError::Rejected(reason)) => {
                let current = ch
                    .store()
                    .read(|r| conversation_scopes::get(r, ws, &target_hash))?;
                if current
                    .as_ref()
                    .is_some_and(|s| s.effective_state() == ScopeState::Merged)
                {
                    if merge_redirects >= MAX_SCOPE_MERGE_REDIRECT_RETRIES {
                        return Ok(ResetOutcome::UnresolvableMerge);
                    }
                    merge_redirects += 1;
                    match ch
                        .store()
                        .read(|r| resolve_live_target_scope(r, ws, &target_hash))?
                    {
                        Ok(terminal) => {
                            target_hash = terminal.scope_hash;
                            continue;
                        }
                        Err(_) => return Ok(ResetOutcome::UnresolvableMerge),
                    }
                }
                return Err(StoreError::Rejected(reason).into());
            }
            Err(StoreError::Conflict(err)) if conflict_retries < MAX_RESET_CONFLICT_RETRIES => {
                let _ = err;
                conflict_retries += 1;
            }
            Err(StoreError::Busy(_)) if conflict_retries < MAX_RESET_CONFLICT_RETRIES => {
                conflict_retries += 1;
            }
            Err(err) => return Err(err.into()),
        }
    };

    let (scope, previous_generation, previous_session_id) = match committed {
        ResetGenerationOutcome::Duplicate { scope } => {
            record_lifecycle(scope.scope_kind, "dedup_drop");
            return Ok(ResetOutcome::Duplicate { scope });
        }
        ResetGenerationOutcome::Reset {
            scope,
            previous_generation,
            previous_session_id,
        } => (scope, previous_generation, previous_session_id),
    };

    // Coordinate the synchronous slot cancellation with `dispatch_next_turn`'s claim + register
    // critical section, dropping the scope mutex strictly before awaiting drain or ending the session.
    let slot = {
        let mutex = rt.scope_mutex(ws, &scope.scope_hash);
        let _guard = mutex.lock().await;
        rt.cancel_active_turn_up_to(ws, &scope.scope_hash, previous_generation)
    };
    if let Some(slot) = slot {
        let _ = tokio::time::timeout(SCOPE_RESET_DRAIN_TIMEOUT, slot.done.cancelled()).await;
        let cancelled = ch.store().write(|w| {
            conversation_scopes::transition_turn_status(
                w,
                ws,
                &slot.turn_id,
                TurnStatus::Running,
                slot.generation,
                TurnStatus::Cancelled,
                None,
                Some(now_ms),
            )
        })?;
        if cancelled {
            let started = rt
                .release_active_turn(ws, &scope.scope_hash, &slot.turn_id)
                .unwrap_or(slot.started_at_ms);
            record_turn_terminal("cancelled", started, now_ms);
        }
    }

    rt.clear_pending_task_summaries(ws, &scope.scope_hash);
    if let Some(prev_sid) = previous_session_id.as_deref() {
        rt.clear_session_cursor(prev_sid);
        if let Err(err) = core.end_scope_session(ws, prev_sid).await {
            tracing::warn!(
                ws,
                scope_hash = %scope.scope_hash,
                session_id = prev_sid,
                "failed to end retired scope session after reset: {err}"
            );
        }
    }

    let running_tasks = ch.store().read(|r| {
        conversation_scopes::list_tasks_by_scope_status(
            r,
            ws,
            &scope.scope_hash,
            ScopeTaskStatus::Running,
            SCOPE_LIST_PAGE_SIZE,
        )
    })?;
    let confirmation_text = format_reset_confirmation(command, &running_tasks);
    record_lifecycle(scope.scope_kind, "reset");
    Ok(ResetOutcome::Reset {
        scope,
        previous_generation,
        previous_session_id,
        running_tasks,
        confirmation_text,
    })
}

pub(crate) async fn handle_inbound_control(
    rt: &ScopeRuntime,
    ch: &Channels,
    core: Arc<dyn Core>,
    cmd: ScopeControlInput,
    now_ms: i64,
) -> ChannelResult<Response> {
    let opened = ch.store().write(|w| {
        conversation_scopes::open_or_get(
            w,
            &OpenScope {
                scope_ref: &cmd.scope_ref,
                title: Some(&cmd.space_name),
                connection_id: Some(&cmd.connection_id),
                owner_user_id: &cmd.owner_user_id,
                parent_scope_hash: None,
                tool_scope: cmd.tool_scope.as_ref(),
                now_ms,
            },
        )
    })?;
    if opened.scope.owner_user_id != cmd.owner_user_id {
        return Ok(Response::skipped(super::LABEL_SCOPE_SKIPPED_OWNER_MISMATCH));
    }
    if let ScopeControlCommand::Task(sub) = cmd.command.clone() {
        return super::tasks::handle_task_command(rt, ch, core, opened.scope, &cmd, sub, now_ms)
            .await;
    }
    let cmd_str = cmd.command.as_str();
    let mkey = scope_mutation_key(&cmd.space_id, &cmd.external_id);
    let outcome = match execute_reset(
        rt,
        ch,
        core,
        &cmd.ws,
        &opened.scope.scope_hash,
        &mkey,
        cmd.command,
        now_ms,
    )
    .await
    {
        Ok(out) => out,
        Err(err) => {
            tracing::warn!(
                ws = %cmd.ws,
                scope_hash = %opened.scope.scope_hash,
                command = cmd_str,
                "scope control reset failed: {err}"
            );
            return Ok(Response::skipped(LABEL_SCOPE_RESET_FAILED));
        }
    };

    match outcome {
        ResetOutcome::Duplicate { .. } => Ok(Response::skipped(LABEL_SCOPE_RESET_DEDUP)),
        ResetOutcome::UnresolvableMerge => {
            record_lifecycle(opened.scope.scope_kind, "merge_resolve_error");
            Ok(Response::skipped(LABEL_SCOPE_SKIPPED_MERGE_ERROR))
        }
        ResetOutcome::Reset {
            scope,
            confirmation_text,
            ..
        } => {
            ch.react_instant_intent_for_scope_control(
                &cmd.message_id,
                &cmd.connection_id,
                steve_types::ReactionIntent::Action,
            )
            .await;
            let out_message_id = super::queue::deliver_control_confirmation(
                ch,
                &cmd.ws,
                &cmd.connection_id,
                &cmd.space_id,
                &scope,
                &cmd.message_id,
                &cmd.external_id,
                cmd.thread_key.as_deref(),
                "scope_reset",
                &confirmation_text,
                now_ms,
            )
            .await;
            Ok(Response {
                by: By::Trigger {
                    instruction: cmd_str.to_string(),
                },
                act: Act::Reply,
                rule: None,
                label: LABEL_SCOPE_RESET.to_string(),
                decision_id: None,
                out_message_id,
                item_id: None,
                composer_skip: None,
            })
        }
    }
}

/// Tightens `tool_scope` and resets generation for every open channel scope bound to `space_id`
/// whose effective audience widened or tool tier narrowed after a membership change.
pub async fn handle_membership_changed(
    rt: &ScopeRuntime,
    ch: &Channels,
    core: Arc<dyn Core>,
    ws: &str,
    conn_id: &str,
    space_id: &str,
    now_ms: i64,
) -> ChannelResult<usize> {
    let allow_tier_c = ch.allow_external_command_cross_source_tools();
    let mut reset_count = 0usize;
    let mut failed_count = 0usize;
    let mut last_err: Option<crate::ChannelError> = None;
    let mut after: Option<(i64, String)> = None;
    let mut seen: HashSet<String> = HashSet::new();
    loop {
        let cursor = after.as_ref().map(|(ts, hash)| (*ts, hash.as_str()));
        let scopes = ch.store().read(|r| {
            conversation_scopes::list_open_scopes_for_container(
                r,
                ws,
                ScopeSurface::Channel,
                space_id,
                cursor,
                SCOPE_LIST_PAGE_SIZE,
            )
        })?;
        let page_len = scopes.len();
        if page_len == 0 {
            break;
        }
        after = scopes
            .last()
            .map(|s| (s.last_activity_at, s.scope_hash.clone()));
        for scope in scopes {
            if !seen.insert(scope.scope_hash.clone()) {
                continue;
            }
            let effective_conn = scope.connection_id.as_deref().unwrap_or(conn_id);
            let next_scope = ch.store().read(|r| -> ChannelResult<_> {
                let Some(space) = space_rows::get_in_workspace(r, ws, space_id)? else {
                    return Ok(None);
                };
                Channels::compute_scope_tool_scope(
                    r,
                    ch.connections(),
                    ws,
                    &space,
                    effective_conn,
                    &scope.owner_user_id,
                    now_ms,
                    allow_tier_c,
                )
            })?;
            let (mkey, tool_scope_update) = match next_scope.as_ref() {
                None => {
                    if scope.active_session_id.is_none() && scope.tool_scope.is_none() {
                        continue;
                    }
                    (
                        format!(
                            "membership:{space_id}:{now_ms}:unavailable:{}",
                            scope.generation
                        ),
                        Some(None),
                    )
                }
                Some(ts) => {
                    if !tool_scope_requires_reset(scope.tool_scope.as_ref(), ts) {
                        continue;
                    }
                    (
                        format!(
                            "membership:{space_id}:{now_ms}:{:?}:{:?}:{}",
                            ts.boundary, ts.tier, scope.generation
                        ),
                        Some(Some(ts)),
                    )
                }
            };
            match execute_reset_with_tool_scope(
                rt,
                ch,
                core.clone(),
                ws,
                &scope.scope_hash,
                &mkey,
                ScopeControlCommand::New,
                tool_scope_update,
                now_ms,
            )
            .await
            {
                Ok(ResetOutcome::Reset { .. }) => {
                    if let Err(err) = super::promote::cancel_running_research_tasks_silently(
                        rt,
                        ch,
                        core.clone(),
                        ws,
                        &scope.scope_hash,
                        now_ms,
                    )
                    .await
                    {
                        failed_count += 1;
                        tracing::warn!(
                            ws,
                            space_id,
                            scope_hash = %scope.scope_hash,
                            "failed to cancel running promoted research tasks after membership change: {err}"
                        );
                        last_err = Some(err);
                    }
                    reset_count += 1;
                }
                Ok(_) => {}
                Err(err) => {
                    failed_count += 1;
                    tracing::warn!(
                        ws,
                        space_id,
                        scope_hash = %scope.scope_hash,
                        "failed to reset open conversation scope after membership change: {err}"
                    );
                    last_err = Some(err);
                }
            }
        }
        if page_len < SCOPE_LIST_PAGE_SIZE as usize {
            break;
        }
    }
    if let Some(err) = last_err {
        tracing::warn!(
            ws,
            space_id,
            reset_count,
            failed_count,
            "membership change sweep completed with per-scope reset failures"
        );
        return Err(err);
    }
    Ok(reset_count)
}
