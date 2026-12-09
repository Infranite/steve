//! Single-scope serial turn queue, item-less core session dispatch with generation CAS, outbound
//! delivery with fail-closed cumulative disclosure, and `WorkEvent::Session` completion intake.

use std::sync::Arc;

use steve_channel_api::{
    MessageLocator, PlatformMessageId, RemoteSpaceId, SpaceKind as V2SpaceKind, ThreadId,
    ThreadTarget,
};
use steve_flow::{Core, ScopeSessionError, ScopeSessionRequest};
use steve_store::StoreError;
use steve_store::channel_message_repo::ingress;
use steve_store::channel_spaces::rows as space_rows;
use steve_store::conversation_scopes::{
    self, ConversationScope, NewScopeTurn, OpenScope, ScopeState, ScopeTurn, TurnRouteKind,
    TurnStatus,
};
use steve_types::ScopeKind;

use super::control::{self, ResetOutcome};
use super::disclosure::{self, DisclosureDecision};
use super::resolve::{
    ScopeControlCommand, ScopeTurnInput, extract_thread_refs, format_prompt_with_thread_refs,
    resolve_live_target_scope, tool_scope_requires_reset,
};
use super::{
    LABEL_SCOPE_QUEUED, LABEL_SCOPE_SKIPPED_MERGE_ERROR, LABEL_SCOPE_SKIPPED_OWNER_MISMATCH,
    MAX_SCOPE_GENERATION_RETRIES, MAX_SCOPE_MERGE_REDIRECT_RETRIES, SCOPE_SESSION_EVENT_PAGE,
    ScopeRuntime, load_scope_surface_target, record_lifecycle, record_turn_outcome,
    record_turn_terminal, scope_mutation_key,
};
use crate::deliver::{OutTarget, operation_message_id};
use crate::outbound_v2::degrade::{OutboundAttribution, OutboundBody, OutboundIntent};
use crate::outbound_v2::gate::{WriteGateCx, WriteGatePath, WriteGateRequirement};
use crate::outbound_v2::sender::{PersistOutboundCx, send_intent};
use crate::respond::{By, Response};
use crate::rules::Act;
use crate::spaces::Mode;
use crate::{ChannelResult, Channels, bindings};

/// Result of attempting to persist an inbound turn onto a scope queue.
#[derive(Debug, Clone)]
pub enum EnqueueOutcome {
    Queued {
        scope: ConversationScope,
        turn: ScopeTurn,
        created_scope: bool,
    },
    Duplicate {
        scope: ConversationScope,
        turn: ScopeTurn,
    },
    OwnerMismatch {
        scope_kind: ScopeKind,
    },
    UnresolvableMerge {
        scope_kind: ScopeKind,
    },
}

/// Result of attempting to advance a scope's single serial foreground worker by one turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchStep {
    Idle,
    AlreadyRunning,
    Contended,
    Dispatched { turn_id: String, session_id: String },
    StaleGenerationAborted { turn_id: String },
    Failed { turn_id: String },
}

/// Outcome of finalizing a running scope turn with an assistant reply candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnCompletionOutcome {
    NotRunning,
    Delivered {
        message_id: Option<String>,
    },
    Drafted {
        message_id: String,
        decision_id: String,
        reason: &'static str,
    },
    AbortedStaleGeneration,
    Failed,
}

/// Opens (or reopens via atomic reset when `expired`/`closed`) the target scope, redirects through
/// `resolve_merge_target` when `merged`, tightens `tool_scope` when the audience widened, and
/// enqueues a `queued` turn row idempotently without calling any async core RPC under locks.
pub(crate) async fn enqueue_turn_for_input(
    rt: &ScopeRuntime,
    ch: &Channels,
    core: Arc<dyn Core>,
    input: &ScopeTurnInput,
    now_ms: i64,
) -> ChannelResult<EnqueueOutcome> {
    let mut target_ref = input.scope_ref.clone();
    let mut merge_redirects = 0usize;
    let mut gen_retries = 0usize;

    loop {
        let opened = ch.store().write(|w| {
            conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &target_ref,
                    title: Some(&input.space_name),
                    connection_id: Some(&input.connection_id),
                    owner_user_id: &input.owner_user_id,
                    parent_scope_hash: None,
                    tool_scope: input.tool_scope.as_ref(),
                    now_ms,
                },
            )
        })?;
        let mut scope = opened.scope;
        let created_scope = opened.created;
        if scope.workspace_id.as_str() != input.ws || scope.owner_user_id != input.owner_user_id {
            return Ok(EnqueueOutcome::OwnerMismatch {
                scope_kind: scope.scope_kind,
            });
        }

        match scope.effective_state() {
            ScopeState::Merged => {
                if merge_redirects >= MAX_SCOPE_MERGE_REDIRECT_RETRIES {
                    return Ok(EnqueueOutcome::UnresolvableMerge {
                        scope_kind: scope.scope_kind,
                    });
                }
                merge_redirects += 1;
                match ch
                    .store()
                    .read(|r| resolve_live_target_scope(r, &input.ws, &scope.scope_hash))?
                {
                    Ok(terminal) => {
                        target_ref = terminal.scope_ref();
                        continue;
                    }
                    Err(_) => {
                        return Ok(EnqueueOutcome::UnresolvableMerge {
                            scope_kind: scope.scope_kind,
                        });
                    }
                }
            }
            ScopeState::Expired | ScopeState::Closed => {
                let reopen_key = format!(
                    "reopen:{}",
                    scope_mutation_key(&input.space_id, &input.external_id)
                );
                match control::execute_reset(
                    rt,
                    ch,
                    core.clone(),
                    &input.ws,
                    &scope.scope_hash,
                    &reopen_key,
                    ScopeControlCommand::New,
                    now_ms,
                )
                .await?
                {
                    ResetOutcome::Reset { scope: fresh, .. }
                    | ResetOutcome::Duplicate { scope: fresh } => scope = fresh,
                    ResetOutcome::UnresolvableMerge => {
                        return Ok(EnqueueOutcome::UnresolvableMerge {
                            scope_kind: scope.scope_kind,
                        });
                    }
                }
            }
            ScopeState::Open => {
                if !created_scope
                    && let Some(next_ts) = input.tool_scope.as_ref()
                    && tool_scope_requires_reset(scope.tool_scope.as_ref(), next_ts)
                {
                    ch.store().write(|w| {
                        conversation_scopes::set_tool_scope(
                            w,
                            &input.ws,
                            &scope.scope_hash,
                            Some(next_ts),
                            now_ms,
                        )
                    })?;
                    let mkey = format!(
                        "tighten:{}:{}",
                        scope_mutation_key(&input.space_id, &input.external_id),
                        scope.generation
                    );
                    match control::execute_reset(
                        rt,
                        ch,
                        core.clone(),
                        &input.ws,
                        &scope.scope_hash,
                        &mkey,
                        ScopeControlCommand::New,
                        now_ms,
                    )
                    .await?
                    {
                        ResetOutcome::Reset { scope: fresh, .. }
                        | ResetOutcome::Duplicate { scope: fresh } => scope = fresh,
                        ResetOutcome::UnresolvableMerge => {
                            return Ok(EnqueueOutcome::UnresolvableMerge {
                                scope_kind: scope.scope_kind,
                            });
                        }
                    }
                }
            }
        }

        let attempted_gen = scope.generation;
        let scope_hash = scope.scope_hash.clone();
        let mut target_item_id = input.primary_item_id.clone();
        let insert_res = ch.store().write(|w| {
            let turn = conversation_scopes::enqueue_turn(
                w,
                &input.ws,
                &NewScopeTurn {
                    scope_hash: &scope_hash,
                    generation: attempted_gen,
                    turn_seq: None,
                    trigger_message_id: &input.message_id,
                    trigger_external_id: Some(&input.external_id),
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: target_item_id.as_deref(),
                    reaction_emoji: None,
                    now_ms,
                },
            )?;
            let _ = conversation_scopes::touch_activity(w, &input.ws, &scope_hash, now_ms)?;
            Ok::<_, StoreError>(turn)
        });

        match insert_res {
            Ok(turn) => {
                record_lifecycle(
                    scope.scope_kind,
                    if created_scope { "open" } else { "continue" },
                );
                record_turn_outcome("queued");
                return Ok(EnqueueOutcome::Queued {
                    scope,
                    turn,
                    created_scope,
                });
            }
            Err(StoreError::NotFound(_)) if target_item_id.take().is_some() => {
                tracing::warn!(
                    ws = %input.ws,
                    scope_hash = %scope_hash,
                    "dropping vanished target_item_id while enqueueing scope turn"
                );
                let retry = ch.store().write(|w| {
                    let turn = conversation_scopes::enqueue_turn(
                        w,
                        &input.ws,
                        &NewScopeTurn {
                            scope_hash: &scope_hash,
                            generation: attempted_gen,
                            turn_seq: None,
                            trigger_message_id: &input.message_id,
                            trigger_external_id: Some(&input.external_id),
                            route_kind: TurnRouteKind::Answer,
                            target_item_id: None,
                            reaction_emoji: None,
                            now_ms,
                        },
                    )?;
                    let _ = conversation_scopes::touch_activity(w, &input.ws, &scope_hash, now_ms)?;
                    Ok::<_, StoreError>(turn)
                })?;
                record_lifecycle(
                    scope.scope_kind,
                    if created_scope { "open" } else { "continue" },
                );
                record_turn_outcome("queued");
                return Ok(EnqueueOutcome::Queued {
                    scope,
                    turn: retry,
                    created_scope,
                });
            }
            Err(StoreError::Conflict(_)) => {
                let diag = ch.store().read(|r| {
                    let dup = conversation_scopes::get_active_turn_by_trigger(
                        r,
                        &input.ws,
                        &scope_hash,
                        &input.message_id,
                    )?;
                    let latest = conversation_scopes::get(r, &input.ws, &scope_hash)?;
                    Ok::<_, StoreError>((dup, latest))
                })?;
                let (dup, latest) = diag;
                if let Some(existing_turn) = dup {
                    record_lifecycle(scope.scope_kind, "dedup_drop");
                    return Ok(EnqueueOutcome::Duplicate {
                        scope: latest.unwrap_or(scope),
                        turn: existing_turn,
                    });
                }
                if let Some(latest_scope) = latest {
                    if latest_scope.effective_state() == ScopeState::Merged {
                        if merge_redirects >= MAX_SCOPE_MERGE_REDIRECT_RETRIES {
                            return Ok(EnqueueOutcome::UnresolvableMerge {
                                scope_kind: latest_scope.scope_kind,
                            });
                        }
                        merge_redirects += 1;
                        match ch.store().read(|r| {
                            resolve_live_target_scope(r, &input.ws, &latest_scope.scope_hash)
                        })? {
                            Ok(terminal) => {
                                target_ref = terminal.scope_ref();
                                continue;
                            }
                            Err(_) => {
                                return Ok(EnqueueOutcome::UnresolvableMerge {
                                    scope_kind: latest_scope.scope_kind,
                                });
                            }
                        }
                    }
                    if latest_scope.generation != attempted_gen
                        && latest_scope.effective_state() == ScopeState::Open
                        && gen_retries < MAX_SCOPE_GENERATION_RETRIES
                    {
                        gen_retries += 1;
                        continue;
                    }
                }
                return Err(StoreError::Conflict("failed to enqueue scope turn".into()).into());
            }
            Err(err) => return Err(err.into()),
        }
    }
}

struct ClaimedTurn {
    scope: ConversationScope,
    turn: ScopeTurn,
    prompt_text: String,
    reusable_session_id: Option<String>,
}

/// Claims at most one `queued` turn for `(ws, scope_hash)` matching its current open generation via
/// CAS [`conversation_scopes::transition_turn_status`], then starts or reuses the item-less core
/// session strictly outside DB transactions and outside the per-scope mutex.
pub async fn dispatch_next_turn(
    rt: &ScopeRuntime,
    ch: &Channels,
    core: Arc<dyn Core>,
    ws: &str,
    scope_hash: &str,
    now_ms: i64,
) -> ChannelResult<DispatchStep> {
    let claimed = {
        let mutex = rt.scope_mutex(ws, scope_hash);
        let _guard = mutex.lock().await;
        let maybe_claim =
            ch.store()
                .write(|w| -> ChannelResult<Result<ClaimedTurn, DispatchStep>> {
                    let Some(scope) = conversation_scopes::get(w, ws, scope_hash)? else {
                        return Ok(Err(DispatchStep::Idle));
                    };
                    if scope.effective_state() != ScopeState::Open {
                        return Ok(Err(DispatchStep::Idle));
                    }
                    let running = conversation_scopes::list_turns_by_scope_status(
                        w,
                        ws,
                        scope_hash,
                        TurnStatus::Running,
                        Some(scope.generation),
                        1,
                    )?;
                    if !running.is_empty() {
                        return Ok(Err(DispatchStep::AlreadyRunning));
                    }
                    let queued = conversation_scopes::list_turns_by_scope_status(
                        w,
                        ws,
                        scope_hash,
                        TurnStatus::Queued,
                        Some(scope.generation),
                        1,
                    )?;
                    let Some(turn) = queued.into_iter().next() else {
                        return Ok(Err(DispatchStep::Idle));
                    };
                    let transitioned = conversation_scopes::transition_turn_status(
                        w,
                        ws,
                        &turn.id,
                        TurnStatus::Queued,
                        scope.generation,
                        TurnStatus::Running,
                        None,
                        None,
                    )?;
                    if !transitioned {
                        return Ok(Err(DispatchStep::Contended));
                    }
                    let stored = ingress::stored(w, &turn.trigger_message_id)?;
                    let raw_text = stored
                        .as_ref()
                        .map(|m| crate::media::with_unread_note(&m.text, &m.attachments))
                        .unwrap_or_default();
                    let reply_mid = stored
                        .as_ref()
                        .and_then(|m| m.reply_to_message_id.as_deref());
                    let (_, refs) = extract_thread_refs(
                        w,
                        ws,
                        Some(scope_hash),
                        &raw_text,
                        reply_mid,
                        turn.target_item_id.as_deref(),
                    )?;
                    let prompt_text = format_prompt_with_thread_refs(&raw_text, &refs);
                    let reusable_session_id = scope.active_session_id.clone();
                    Ok(Ok(ClaimedTurn {
                        scope,
                        turn,
                        prompt_text,
                        reusable_session_id,
                    }))
                })?;
        match maybe_claim {
            Ok(claim) => {
                rt.register_active_turn(
                    ws,
                    scope_hash,
                    claim.turn.id.clone(),
                    claim.turn.generation,
                    now_ms,
                );
                claim
            }
            Err(step) => return Ok(step),
        }
    };

    let ClaimedTurn {
        scope,
        turn,
        prompt_text,
        reusable_session_id,
    } = claimed;

    let session_live =
        match reusable_session_id.as_deref() {
            Some(sid) => ch.store().sessions().get(sid)?.is_some_and(|s| {
                s.workspace_id == ws && s.item_id.is_none() && s.status != "ended"
            }),
            None => false,
        };

    if session_live && let Some(sid) = reusable_session_id {
        match core
            .send_scope_session_message(ws, &sid, &prompt_text, &scope.owner_user_id)
            .await
        {
            Ok(()) => {
                return Ok(DispatchStep::Dispatched {
                    turn_id: turn.id,
                    session_id: sid,
                });
            }
            Err(ScopeSessionError::Conflict(_)) => {
                // Session ended concurrently: only start a replacement if generation is unchanged.
                let still_current = ch.store().read(|r| {
                    Ok::<_, StoreError>(conversation_scopes::get(r, ws, scope_hash)?.is_some_and(
                        |s| {
                            s.effective_state() == ScopeState::Open
                                && s.generation == turn.generation
                        },
                    ))
                })?;
                if !still_current {
                    cancel_claimed_turn(rt, ch, ws, scope_hash, &turn, now_ms)?;
                    return Ok(DispatchStep::StaleGenerationAborted { turn_id: turn.id });
                }
            }
            Err(err) => {
                tracing::warn!(
                    ws,
                    scope_hash,
                    turn_id = %turn.id,
                    session_id = %sid,
                    "failed to send turn to active scope session: {err}"
                );
                fail_claimed_turn(rt, ch, ws, scope_hash, &turn, now_ms)?;
                return Ok(DispatchStep::Failed { turn_id: turn.id });
            }
        }
    }

    let req = ScopeSessionRequest {
        ws: ws.to_string(),
        scope_hash: scope.scope_hash.clone(),
        generation: turn.generation,
        title: scope
            .title
            .clone()
            .unwrap_or_else(|| format!("IM scope {}", scope.scope_key)),
        opening: Some(prompt_text),
        cwd: String::new(),
        bot: None,
        system_context: None,
        tool_scope: scope.tool_scope.clone(),
        actor: scope.owner_user_id.clone(),
    };
    let new_sid = match core.start_scope_session(req).await {
        Ok(sid) => sid,
        Err(err) => {
            tracing::warn!(
                ws,
                scope_hash,
                turn_id = %turn.id,
                "failed to start scope session: {err}"
            );
            fail_claimed_turn(rt, ch, ws, scope_hash, &turn, now_ms)?;
            return Ok(DispatchStep::Failed { turn_id: turn.id });
        }
    };

    let bound_ok = ch.store().write(|w| {
        conversation_scopes::set_active_session_if_generation(
            w,
            ws,
            scope_hash,
            turn.generation,
            Some(&new_sid),
            now_ms,
        )
    });
    match bound_ok {
        Ok(true) => Ok(DispatchStep::Dispatched {
            turn_id: turn.id,
            session_id: new_sid,
        }),
        Ok(false) => {
            // Generation advanced (or scope merged) while `start_scope_session` was in flight:
            // immediately end the newly created session so it can never revive stale context.
            rt.clear_session_cursor(&new_sid);
            if let Err(err) = core.end_scope_session(ws, &new_sid).await {
                tracing::warn!(
                    ws,
                    scope_hash,
                    session_id = %new_sid,
                    "failed to end late-bound scope session after generation CAS miss: {err}"
                );
            }
            cancel_claimed_turn(rt, ch, ws, scope_hash, &turn, now_ms)?;
            Ok(DispatchStep::StaleGenerationAborted { turn_id: turn.id })
        }
        Err(err) => {
            rt.clear_session_cursor(&new_sid);
            let _ = core.end_scope_session(ws, &new_sid).await;
            fail_claimed_turn(rt, ch, ws, scope_hash, &turn, now_ms)?;
            Err(err.into())
        }
    }
}

fn cancel_claimed_turn(
    rt: &ScopeRuntime,
    ch: &Channels,
    ws: &str,
    scope_hash: &str,
    turn: &ScopeTurn,
    now_ms: i64,
) -> ChannelResult<()> {
    let changed = ch.store().write(|w| {
        conversation_scopes::transition_turn_status(
            w,
            ws,
            &turn.id,
            TurnStatus::Running,
            turn.generation,
            TurnStatus::Cancelled,
            None,
            Some(now_ms),
        )
    })?;
    let started = rt
        .release_active_turn(ws, scope_hash, &turn.id)
        .unwrap_or(turn.created_at);
    if changed {
        record_turn_terminal("cancelled", started, now_ms);
    }
    Ok(())
}

fn fail_claimed_turn(
    rt: &ScopeRuntime,
    ch: &Channels,
    ws: &str,
    scope_hash: &str,
    turn: &ScopeTurn,
    now_ms: i64,
) -> ChannelResult<()> {
    let changed = ch.store().write(|w| {
        conversation_scopes::transition_turn_status(
            w,
            ws,
            &turn.id,
            TurnStatus::Running,
            turn.generation,
            TurnStatus::Failed,
            None,
            Some(now_ms),
        )
    })?;
    let started = rt
        .release_active_turn(ws, scope_hash, &turn.id)
        .unwrap_or(turn.created_at);
    if changed {
        record_turn_terminal("failed", started, now_ms);
    }
    Ok(())
}

pub(crate) async fn handle_inbound_turn(
    rt: &ScopeRuntime,
    ch: &Channels,
    core: Arc<dyn Core>,
    input: ScopeTurnInput,
    now_ms: i64,
) -> ChannelResult<Response> {
    let enqueued = enqueue_turn_for_input(rt, ch, core.clone(), &input, now_ms).await?;
    let scope_hash = match enqueued {
        EnqueueOutcome::Queued { scope, .. } => scope.scope_hash,
        EnqueueOutcome::Duplicate { .. } => {
            return Ok(Response::skipped(super::LABEL_SCOPE_RESET_DEDUP));
        }
        EnqueueOutcome::OwnerMismatch { scope_kind } => {
            record_lifecycle(scope_kind, "owner_mismatch");
            return Ok(Response::skipped(LABEL_SCOPE_SKIPPED_OWNER_MISMATCH));
        }
        EnqueueOutcome::UnresolvableMerge { scope_kind } => {
            record_lifecycle(scope_kind, "merge_resolve_error");
            return Ok(Response::skipped(LABEL_SCOPE_SKIPPED_MERGE_ERROR));
        }
    };
    let _ = dispatch_next_turn(rt, ch, core, &input.ws, &scope_hash, now_ms).await?;
    Ok(Response {
        by: By::Trigger {
            instruction: input.instruction,
        },
        act: Act::Reply,
        rule: None,
        label: LABEL_SCOPE_QUEUED.to_string(),
        decision_id: None,
        out_message_id: None,
        item_id: input.primary_item_id,
        composer_skip: None,
    })
}

fn map_v2_space_kind(kind: &str) -> V2SpaceKind {
    if kind == "dm" {
        V2SpaceKind::Direct
    } else {
        V2SpaceKind::Group
    }
}

fn build_scope_target(
    space: &crate::spaces::SpaceRow,
    scope: &ConversationScope,
    trigger_external_id: Option<&str>,
    thread_key_override: Option<&str>,
) -> (RemoteSpaceId, ThreadTarget, Option<MessageLocator>) {
    let remote_space = RemoteSpaceId::new(space.external_id.clone());
    let thread = match scope.scope_kind {
        ScopeKind::Topic => ThreadTarget::Existing {
            thread_id: ThreadId::new(scope.scope_key.clone()),
        },
        ScopeKind::ReplyTree | ScopeKind::Container => thread_key_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|tid| ThreadTarget::Existing {
                thread_id: ThreadId::new(tid.to_string()),
            })
            .unwrap_or(ThreadTarget::MainTimeline),
    };
    let reply_to = trigger_external_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|ext| {
            MessageLocator::from_platform(remote_space.clone(), PlatformMessageId::new(ext))
        });
    (remote_space, thread, reply_to)
}

#[allow(clippy::too_many_arguments)]
fn persist_fail_closed_draft(
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    space: &crate::spaces::SpaceRow,
    scope: &ConversationScope,
    turn: &ScopeTurn,
    trigger_external_id: Option<String>,
    text: &str,
    now_ms: i64,
) -> ChannelResult<(String, String)> {
    let op_id = format!("scope_turn:{}:draft", turn.id);
    let msg_id = operation_message_id(ws, &op_id);
    ch.store().write(|w| {
        if let Some(row) = steve_store::channel_message_repo::outbound::approval(w, ws, &msg_id)?
            && let Some(dec_id) = row.decision
        {
            return Ok((msg_id, dec_id));
        }
        let space_name = crate::spaces::display_title(w, space)?;
        let target = OutTarget {
            ws: ws.to_string(),
            connection_id: connection_id.to_string(),
            mode: Mode::Own,
            space_id: space.id.clone(),
            space_name,
            reply_to: trigger_external_id,
            thread_key: (scope.scope_kind == ScopeKind::Topic).then(|| scope.scope_key.clone()),
            persona_id: None,
            source_message_id: Some(turn.trigger_message_id.clone()),
            burst_id: None,
        };
        crate::respond::open_draft_as(w, &target, text, now_ms, msg_id)
    })
}

/// Applies the fail-closed cumulative disclosure gate and post-check TOCTOU validation to
/// `candidate_text`, enforces the `channel.v2` write gate before sending, transitions the running
/// turn atomically (`delivered` / `drafted` / `cancelled` / `failed`), and wakes the next queued
/// turn for the same scope.
#[allow(clippy::too_many_arguments)]
pub async fn complete_running_turn_with_reply(
    rt: &ScopeRuntime,
    ch: &Channels,
    core: Arc<dyn Core>,
    ws: &str,
    scope_hash: &str,
    turn_id: &str,
    expected_generation: i64,
    candidate_text: &str,
    now_ms: i64,
) -> ChannelResult<TurnCompletionOutcome> {
    let loaded = ch.store().read(|r| {
        let Some(scope) = conversation_scopes::get(r, ws, scope_hash)? else {
            return Ok(None);
        };
        let Some(turn) = conversation_scopes::get_turn(r, ws, turn_id)? else {
            return Ok(None);
        };
        Ok::<_, StoreError>(Some((scope, turn)))
    })?;
    let Some((scope, turn)) = loaded else {
        return Ok(TurnCompletionOutcome::NotRunning);
    };
    if turn.scope_hash != scope_hash || turn.status != TurnStatus::Running {
        return Ok(TurnCompletionOutcome::NotRunning);
    }
    if turn.generation != expected_generation || scope.generation != expected_generation {
        cancel_claimed_turn(rt, ch, ws, scope_hash, &turn, now_ms)?;
        return Ok(TurnCompletionOutcome::AbortedStaleGeneration);
    }
    let Some(connection_id) = scope.connection_id.as_deref() else {
        fail_claimed_turn(rt, ch, ws, scope_hash, &turn, now_ms)?;
        return Ok(TurnCompletionOutcome::Failed);
    };
    let Some((space, trigger_ext, audience_said)) =
        load_scope_surface_target(ch, ws, &scope, &turn.trigger_message_id)?
    else {
        fail_claimed_turn(rt, ch, ws, scope_hash, &turn, now_ms)?;
        return Ok(TurnCompletionOutcome::Failed);
    };

    let verdict = disclosure::check_cumulative_disclosure(
        ch,
        ws,
        connection_id,
        &space.id,
        scope_hash,
        expected_generation,
        candidate_text,
        audience_said,
        now_ms,
    )
    .await;

    let outcome = match verdict {
        DisclosureDecision::AbortStaleGeneration => {
            cancel_claimed_turn(rt, ch, ws, scope_hash, &turn, now_ms)?;
            return Ok(TurnCompletionOutcome::AbortedStaleGeneration);
        }
        DisclosureDecision::Draft { reason } => {
            let (message_id, decision_id) = persist_fail_closed_draft(
                ch,
                ws,
                connection_id,
                &space,
                &scope,
                &turn,
                trigger_ext.or_else(|| turn.trigger_external_id.clone()),
                candidate_text,
                now_ms,
            )?;
            let changed = ch.store().write(|w| {
                conversation_scopes::transition_turn_status(
                    w,
                    ws,
                    turn_id,
                    TurnStatus::Running,
                    expected_generation,
                    TurnStatus::Drafted,
                    None,
                    Some(now_ms),
                )
            })?;
            let started = rt
                .release_active_turn(ws, scope_hash, turn_id)
                .unwrap_or(turn.created_at);
            if changed {
                record_turn_terminal("drafted_disclosure", started, now_ms);
            }
            TurnCompletionOutcome::Drafted {
                message_id,
                decision_id,
                reason,
            }
        }
        DisclosureDecision::Allow => {
            let Some(bound) = ch.drivers().get(connection_id) else {
                let (message_id, decision_id) = persist_fail_closed_draft(
                    ch,
                    ws,
                    connection_id,
                    &space,
                    &scope,
                    &turn,
                    trigger_ext.or_else(|| turn.trigger_external_id.clone()),
                    candidate_text,
                    now_ms,
                )?;
                let changed = ch.store().write(|w| {
                    conversation_scopes::transition_turn_status(
                        w,
                        ws,
                        turn_id,
                        TurnStatus::Running,
                        expected_generation,
                        TurnStatus::Drafted,
                        None,
                        Some(now_ms),
                    )
                })?;
                let started = rt
                    .release_active_turn(ws, scope_hash, turn_id)
                    .unwrap_or(turn.created_at);
                if changed {
                    record_turn_terminal("drafted_disclosure", started, now_ms);
                }
                let _ = dispatch_next_turn(rt, ch, core, ws, scope_hash, now_ms).await;
                return Ok(TurnCompletionOutcome::Drafted {
                    message_id,
                    decision_id,
                    reason: "driver_unavailable",
                });
            };
            let gate_cx = WriteGateCx {
                ws,
                connection_id,
                hub_space_id: &space.id,
                now_ms,
                requirement: WriteGateRequirement::OwnerCommand,
                text: Some(candidate_text),
            };
            if let Err(err) = crate::outbound_v2::gate::enforce_write_gate(
                WriteGatePath::SendIntent,
                ch.store(),
                &bound,
                &gate_cx,
            ) {
                tracing::warn!(
                    ws,
                    scope_hash,
                    turn_id,
                    "scope reply blocked by write gate: {err}"
                );
                let (message_id, decision_id) = persist_fail_closed_draft(
                    ch,
                    ws,
                    connection_id,
                    &space,
                    &scope,
                    &turn,
                    trigger_ext.or_else(|| turn.trigger_external_id.clone()),
                    candidate_text,
                    now_ms,
                )?;
                let changed = ch.store().write(|w| {
                    conversation_scopes::transition_turn_status(
                        w,
                        ws,
                        turn_id,
                        TurnStatus::Running,
                        expected_generation,
                        TurnStatus::Drafted,
                        None,
                        Some(now_ms),
                    )
                })?;
                let started = rt
                    .release_active_turn(ws, scope_hash, turn_id)
                    .unwrap_or(turn.created_at);
                if changed {
                    record_turn_terminal("drafted_disclosure", started, now_ms);
                }
                let _ = dispatch_next_turn(rt, ch, core, ws, scope_hash, now_ms).await;
                return Ok(TurnCompletionOutcome::Drafted {
                    message_id,
                    decision_id,
                    reason: "write_gate_blocked",
                });
            }

            let effective_ext = trigger_ext
                .as_deref()
                .or(turn.trigger_external_id.as_deref());
            let (remote_space, thread, reply_to) =
                build_scope_target(&space, &scope, effective_ext, None);
            let sender_account_id = ch
                .store()
                .read(|r| bindings::connection_account(r, ws, connection_id))
                .ok()
                .map(|(acc, _)| acc);
            let intent = OutboundIntent {
                space_id: remote_space,
                space_kind: map_v2_space_kind(&space.kind),
                thread,
                reply_to,
                broadcast_to_space: false,
                body: OutboundBody::Markdown(candidate_text.to_string()),
                requester: None,
                attribution: OutboundAttribution {
                    signature: None,
                    recipient: None,
                    show_ai_mark: true,
                },
                idempotency_key: format!("scope_turn:{turn_id}:final"),
                silent: false,
                suppress_link_previews: true,
            };
            let persist = PersistOutboundCx {
                ws: ws.to_string(),
                connection_id: connection_id.to_string(),
                space_id: space.id.clone(),
                reply_to_message_id: Some(turn.trigger_message_id.clone()),
                sender_account_id,
                on_behalf: "owner_command".to_string(),
            };
            match send_intent(&bound, Some(ch.store()), Some(&persist), &intent).await {
                Ok(delivery) => {
                    let sent_msg_id = delivery.chunks.first().and_then(|c| c.message_id.clone());
                    let changed = ch.store().write(|w| {
                        let _ = conversation_scopes::record_turn_send(
                            w,
                            ws,
                            turn_id,
                            false,
                            true,
                            Some(now_ms),
                        )?;
                        let ok = conversation_scopes::transition_turn_status(
                            w,
                            ws,
                            turn_id,
                            TurnStatus::Running,
                            expected_generation,
                            TurnStatus::Delivered,
                            None,
                            Some(now_ms),
                        )?;
                        let _ = conversation_scopes::touch_activity(w, ws, scope_hash, now_ms)?;
                        Ok::<_, StoreError>(ok)
                    })?;
                    let started = rt
                        .release_active_turn(ws, scope_hash, turn_id)
                        .unwrap_or(turn.created_at);
                    if changed {
                        record_turn_terminal("delivered", started, now_ms);
                    }
                    TurnCompletionOutcome::Delivered {
                        message_id: sent_msg_id,
                    }
                }
                Err(err) => {
                    tracing::warn!(ws, scope_hash, turn_id, "scope reply send failed: {err}");
                    fail_claimed_turn(rt, ch, ws, scope_hash, &turn, now_ms)?;
                    TurnCompletionOutcome::Failed
                }
            }
        }
    };

    if let Err(err) = dispatch_next_turn(rt, ch, core, ws, scope_hash, now_ms).await {
        tracing::warn!(
            ws,
            scope_hash,
            "failed to dispatch next queued scope turn: {err}"
        );
    }
    Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn deliver_control_confirmation(
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    space_id: &str,
    scope: &ConversationScope,
    message_id: &str,
    external_id: &str,
    thread_key: Option<&str>,
    text: &str,
    now_ms: i64,
) -> Option<String> {
    let bound = ch.drivers().get(connection_id)?;
    let space = ch
        .store()
        .read(|r| space_rows::get_in_workspace(r, ws, space_id))
        .ok()
        .flatten()?;
    let gate_cx = WriteGateCx {
        ws,
        connection_id,
        hub_space_id: space_id,
        now_ms,
        requirement: WriteGateRequirement::OwnerCommand,
        text: Some(text),
    };
    if crate::outbound_v2::gate::enforce_write_gate(
        WriteGatePath::SendIntent,
        ch.store(),
        &bound,
        &gate_cx,
    )
    .is_err()
    {
        return None;
    }
    let (remote_space, thread, reply_to) =
        build_scope_target(&space, scope, Some(external_id), thread_key);
    let sender_account_id = ch
        .store()
        .read(|r| bindings::connection_account(r, ws, connection_id))
        .ok()
        .map(|(acc, _)| acc);
    let intent = OutboundIntent {
        space_id: remote_space,
        space_kind: map_v2_space_kind(&space.kind),
        thread,
        reply_to,
        broadcast_to_space: false,
        body: OutboundBody::Plain(text.to_string()),
        requester: None,
        attribution: OutboundAttribution::default(),
        idempotency_key: format!("scope_reset:{}:{external_id}", scope.scope_hash),
        silent: false,
        suppress_link_previews: true,
    };
    let persist = PersistOutboundCx {
        ws: ws.to_string(),
        connection_id: connection_id.to_string(),
        space_id: space_id.to_string(),
        reply_to_message_id: Some(message_id.to_string()),
        sender_account_id,
        on_behalf: "owner_command".to_string(),
    };
    send_intent(&bound, Some(ch.store()), Some(&persist), &intent)
        .await
        .ok()
        .and_then(|d| d.chunks.first().and_then(|c| c.message_id.clone()))
}

fn extract_latest_assistant_text(
    rt: &ScopeRuntime,
    ch: &Channels,
    session_id: &str,
) -> ChannelResult<Option<String>> {
    let after = rt.session_cursor(session_id);
    let events = ch
        .store()
        .events()
        .after(session_id, after, SCOPE_SESSION_EVENT_PAGE)?;
    let mut max_seq = after;
    let mut latest = None;
    for ev in events {
        if ev.seq > max_seq {
            max_seq = ev.seq;
        }
        if matches!(ev.kind.as_str(), "assistant" | "text" | "output")
            && let Some(txt) = ev
                .data
                .get("text")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            latest = Some(txt.to_string());
        }
    }
    if max_seq > after {
        rt.advance_session_cursor(session_id, max_seq);
    }
    Ok(latest)
}

pub(crate) async fn on_session_event(
    rt: &ScopeRuntime,
    ch: &Channels,
    core: Arc<dyn Core>,
    ws: &str,
    session_id: &str,
    now_ms: i64,
) -> ChannelResult<()> {
    let Some(scope) = ch
        .store()
        .read(|r| conversation_scopes::get_by_active_session(r, ws, session_id))?
    else {
        return Ok(());
    };
    let Some(session) = ch.store().sessions().get(session_id)? else {
        return Ok(());
    };
    if session.workspace_id != ws || session.item_id.is_some() {
        return Ok(());
    }
    let running = ch.store().read(|r| {
        conversation_scopes::list_turns_by_scope_status(
            r,
            ws,
            &scope.scope_hash,
            TurnStatus::Running,
            Some(scope.generation),
            1,
        )
    })?;
    let Some(turn) = running.into_iter().next() else {
        return Ok(());
    };
    if turn.generation != scope.generation {
        cancel_claimed_turn(rt, ch, ws, &scope.scope_hash, &turn, now_ms)?;
        return Ok(());
    }
    match session.status.as_str() {
        "idle" => {
            if let Some(reply) = extract_latest_assistant_text(rt, ch, session_id)? {
                let _ = complete_running_turn_with_reply(
                    rt,
                    ch,
                    core,
                    ws,
                    &scope.scope_hash,
                    &turn.id,
                    turn.generation,
                    &reply,
                    now_ms,
                )
                .await?;
            }
        }
        "ended" | "failed" | "error" => {
            rt.clear_session_cursor(session_id);
            fail_claimed_turn(rt, ch, ws, &scope.scope_hash, &turn, now_ms)?;
            let _ = dispatch_next_turn(rt, ch, core, ws, &scope.scope_hash, now_ms).await?;
        }
        _ => {}
    }
    Ok(())
}
