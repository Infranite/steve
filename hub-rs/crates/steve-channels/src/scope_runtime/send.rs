//! Mid-turn and explicit final outbound message delivery (`steve_scope_send`) for persistent IM
//! conversation scope sessions (#1275, part of #1262).
//!
//! Serializes per `turn_id` on weak-referenced `tokio::sync::Mutex` handles (never holding the
//! per-scope mutex across disclosure checks or network sends), enforces message/milestone caps,
//! cooldowns, SHA-256 deduplication, in-flight milestone coalescing, cumulative mid-turn
//! disclosure timing budget (`TURN_DISCLOSURE_TOTAL_BUDGET_MS`), and mandatory full cumulative
//! disclosure on `is_final = true`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use steve_store::conversation_scopes::{
    self, ConversationScope, LiveScopeSessionState, RecordTurnSendOutcome, ScopeSessionRole,
    ScopeState, ScopeTaskKind, ScopeTaskStatus, TurnStatus,
};
use steve_types::{
    DEFAULT_MAX_APPENDS_PER_TASK, DEFAULT_MAX_MILESTONES_PER_TURN, MAX_MESSAGES_PER_TURN,
    TURN_DISCLOSURE_TOTAL_BUDGET_MS,
};

use super::disclosure::{self, DisclosureDecision};
use super::queue::verify_turn_still_dispatchable;
use super::tasks::{
    ChunkSendError, persist_scope_draft, resolve_message_requester, send_chunked_scope_message,
    sha256_hex, task_settling_key,
};
use super::{SCOPE_DISCLOSURE_CHECK_TIMEOUT, ScopeRuntime, load_scope_surface_target};
use crate::Channels;
use crate::thread_append::{
    THREAD_APPEND_MILESTONE_COOLDOWN_MS, THREAD_APPEND_SAME_ERROR_COOLDOWN_MS,
};

/// Maximum number of per-turn mid-turn rate-limiter records retained in memory before
/// oldest-touched eviction.
pub const MAX_SEND_LIMITERS: usize = 4_096;

/// Kind classification for [`ScopeSendRequest`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeSendKind {
    #[default]
    Reply,
    Milestone,
    Notice,
}

/// Strict JSON payload accepted by the direct `steve_scope_send` scope tool.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopeSendRequest {
    pub text: String,
    #[serde(default)]
    pub kind: ScopeSendKind,
    #[serde(default)]
    pub is_final: bool,
    #[serde(default)]
    pub mention_requester: bool,
}

/// Structured status returned to the model by [`ScopeRuntime::scope_send`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ScopeSendOutcome {
    Sent {
        message_id: Option<String>,
        chunks: usize,
        seq: i64,
        is_final: bool,
    },
    AlreadyFinal,
    NotRunning,
    StaleGeneration,
    MessageLimitReached {
        limit: i64,
    },
    MilestoneLimitReached {
        limit: i64,
    },
    CooldownActive {
        retry_after_ms: i64,
    },
    Deduped,
    Coalesced,
    DeferredBudget,
    BlockedByDisclosure {
        reason: &'static str,
        decision_id: String,
    },
}

#[derive(Default)]
struct TurnSendLimiter {
    last_milestone_at_ms: Option<i64>,
    notice_sent_at: HashMap<String, i64>,
    seen_content_hashes: HashSet<String>,
    disclosure_elapsed_ms: i64,
    next_attempt_seq: i64,
}

#[derive(Default)]
pub(crate) struct TurnSendLimiterCache {
    values: HashMap<String, (TurnSendLimiter, u64)>,
    order: VecDeque<(String, u64)>,
    next_stamp: u64,
}

impl TurnSendLimiterCache {
    fn touch(&mut self, turn_id: &str) -> &mut TurnSendLimiter {
        self.next_stamp = self.next_stamp.wrapping_add(1);
        let stamp = self.next_stamp;
        let key = turn_id.to_string();
        if let Some((_, cur_stamp)) = self.values.get_mut(&key) {
            *cur_stamp = stamp;
        } else {
            self.values
                .insert(key.clone(), (TurnSendLimiter::default(), stamp));
        }
        self.order.push_back((key.clone(), stamp));
        while self.values.len() > MAX_SEND_LIMITERS {
            let Some((oldest_id, oldest_stamp)) = self.order.pop_front() else {
                break;
            };
            if self
                .values
                .get(&oldest_id)
                .is_some_and(|(_, cur_stamp)| *cur_stamp == oldest_stamp)
            {
                self.values.remove(&oldest_id);
            }
        }
        if self.order.len() > MAX_SEND_LIMITERS.saturating_mul(2) {
            let values = &self.values;
            self.order
                .retain(|(id, st)| values.get(id).is_some_and(|(_, cur)| cur == st));
        }
        &mut self.values.get_mut(&key).expect("inserted above").0
    }

    fn get(&self, turn_id: &str) -> Option<&TurnSendLimiter> {
        self.values.get(turn_id).map(|(entry, _)| entry)
    }

    pub(crate) fn remove(&mut self, turn_id: &str) {
        self.values.remove(turn_id);
    }

    pub(crate) fn add_disclosure_elapsed_ms(&mut self, turn_id: &str, delta_ms: i64) {
        if delta_ms <= 0 {
            return;
        }
        let entry = self.touch(turn_id);
        entry.disclosure_elapsed_ms = entry.disclosure_elapsed_ms.saturating_add(delta_ms);
    }
}

struct InFlightDisclosureGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for InFlightDisclosureGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

enum InitialSendTarget {
    ForegroundTurn(String),
    Promoted {
        task_id: String,
        task_generation: i64,
    },
    StaleGeneration,
    NotRunning,
}

enum ForegroundSessionCheck {
    ForegroundMatch,
    Promoted {
        task_id: String,
        task_generation: i64,
    },
    StaleGeneration,
    NotRunning,
}

#[allow(clippy::too_many_arguments)]
fn verify_foreground_session_in(
    rt: &ScopeRuntime,
    r: &mut impl steve_store::Read,
    ws: &str,
    scope_hash: &str,
    expected_generation: i64,
    turn_id: &str,
    scope: &ConversationScope,
    session_id: &str,
) -> steve_store::Result<ForegroundSessionCheck> {
    match conversation_scopes::validate_live_scope_session_in(r, ws, session_id)? {
        LiveScopeSessionState::Active {
            binding,
            role:
                ScopeSessionRole::PromotedResearch {
                    task_id,
                    task_generation,
                },
            ..
        } if binding.scope_hash == scope_hash => Ok(ForegroundSessionCheck::Promoted {
            task_id,
            task_generation,
        }),
        LiveScopeSessionState::Active {
            binding,
            role: ScopeSessionRole::Foreground,
            ..
        } if binding.scope_hash == scope_hash => {
            if binding.generation != expected_generation
                || scope.effective_state() != ScopeState::Open
                || scope.generation != expected_generation
            {
                return Ok(ForegroundSessionCheck::StaleGeneration);
            }
            let owns_foreground = scope.active_session_id.as_deref() == Some(session_id)
                || (scope.active_session_id.is_none()
                    && rt.is_turn_dispatching(ws, scope_hash, turn_id));
            if owns_foreground {
                Ok(ForegroundSessionCheck::ForegroundMatch)
            } else {
                Ok(ForegroundSessionCheck::NotRunning)
            }
        }
        LiveScopeSessionState::Denied {
            reason: "scope_generation_stale",
        } => Ok(ForegroundSessionCheck::StaleGeneration),
        LiveScopeSessionState::Active { .. }
        | LiveScopeSessionState::Denied { .. }
        | LiveScopeSessionState::NotScope => Ok(ForegroundSessionCheck::NotRunning),
    }
}

fn load_initial_scope_send_target(
    rt: &ScopeRuntime,
    ch: &Channels,
    ws: &str,
    scope_hash: &str,
    expected_generation: i64,
    session_id: &str,
) -> Result<InitialSendTarget, String> {
    ch.store()
        .read(|r| -> steve_store::Result<InitialSendTarget> {
            match conversation_scopes::validate_live_scope_session_in(r, ws, session_id)? {
                LiveScopeSessionState::Active {
                    binding,
                    role:
                        ScopeSessionRole::PromotedResearch {
                            task_id,
                            task_generation,
                        },
                    ..
                } if binding.scope_hash == scope_hash => Ok(InitialSendTarget::Promoted {
                    task_id,
                    task_generation,
                }),
                LiveScopeSessionState::Active {
                    binding,
                    role: ScopeSessionRole::Foreground,
                    ..
                } if binding.scope_hash == scope_hash => {
                    if binding.generation != expected_generation {
                        return Ok(InitialSendTarget::StaleGeneration);
                    }
                    let Some(scope) = conversation_scopes::get(r, ws, scope_hash)? else {
                        return Ok(InitialSendTarget::NotRunning);
                    };
                    if scope.effective_state() != ScopeState::Open
                        || scope.generation != expected_generation
                    {
                        return Ok(InitialSendTarget::StaleGeneration);
                    }
                    let running = conversation_scopes::list_turns_by_scope_status(
                        r,
                        ws,
                        scope_hash,
                        TurnStatus::Running,
                        Some(expected_generation),
                        1,
                    )?;
                    let Some(turn) = running.into_iter().next() else {
                        return Ok(InitialSendTarget::NotRunning);
                    };
                    let owns_foreground = scope.active_session_id.as_deref() == Some(session_id)
                        || (scope.active_session_id.is_none()
                            && rt.is_turn_dispatching(ws, scope_hash, &turn.id));
                    if owns_foreground {
                        Ok(InitialSendTarget::ForegroundTurn(turn.id))
                    } else {
                        Ok(InitialSendTarget::NotRunning)
                    }
                }
                LiveScopeSessionState::Denied {
                    reason: "scope_generation_stale",
                } => Ok(InitialSendTarget::StaleGeneration),
                LiveScopeSessionState::Active { .. }
                | LiveScopeSessionState::Denied { .. }
                | LiveScopeSessionState::NotScope => Ok(InitialSendTarget::NotRunning),
            }
        })
        .map_err(|e| format!("Failed to read scope turn state: {e}"))
}

fn draft_op_id_for_send(turn_id: &str, next_seq: i64, is_final: bool) -> String {
    if is_final {
        // Matches `queue::FINAL_DRAFT_OP_SUFFIX` so idle settlement distinguishes a drafted final
        // turn from a delivered final turn without extra schema columns.
        format!("scope_turn:{turn_id}:draft")
    } else {
        format!("scope_turn:{turn_id}:msg:{next_seq}:draft")
    }
}

impl ScopeRuntime {
    fn check_non_final_limiter(
        &self,
        key: &str,
        kind: ScopeSendKind,
        is_milestone: bool,
        content_hash: &str,
        now_ms: i64,
    ) -> Result<Duration, ScopeSendOutcome> {
        let map = self.send_limiters.lock().unwrap_or_else(|e| e.into_inner());
        let Some(lim) = map.get(key) else {
            return Ok(SCOPE_DISCLOSURE_CHECK_TIMEOUT);
        };
        if kind == ScopeSendKind::Notice {
            if let Some(&prev) = lim.notice_sent_at.get(content_hash) {
                let elapsed = now_ms.saturating_sub(prev);
                if elapsed < THREAD_APPEND_SAME_ERROR_COOLDOWN_MS {
                    return Err(ScopeSendOutcome::CooldownActive {
                        retry_after_ms: THREAD_APPEND_SAME_ERROR_COOLDOWN_MS - elapsed,
                    });
                }
            }
        } else {
            if lim.seen_content_hashes.contains(content_hash) {
                return Err(ScopeSendOutcome::Deduped);
            }
            if is_milestone && let Some(prev) = lim.last_milestone_at_ms {
                let elapsed = now_ms.saturating_sub(prev);
                if elapsed < THREAD_APPEND_MILESTONE_COOLDOWN_MS {
                    return Err(ScopeSendOutcome::CooldownActive {
                        retry_after_ms: THREAD_APPEND_MILESTONE_COOLDOWN_MS - elapsed,
                    });
                }
            }
        }
        let elapsed_u64 = u64::try_from(lim.disclosure_elapsed_ms.max(0)).unwrap_or(u64::MAX);
        if elapsed_u64 >= TURN_DISCLOSURE_TOTAL_BUDGET_MS {
            return Err(ScopeSendOutcome::DeferredBudget);
        }
        let remaining_ms = TURN_DISCLOSURE_TOTAL_BUDGET_MS.saturating_sub(elapsed_u64);
        Ok(Duration::from_millis(remaining_ms).min(SCOPE_DISCLOSURE_CHECK_TIMEOUT))
    }

    fn next_send_attempt_seq(&self, key: &str, persisted_count: i64) -> i64 {
        let mut map = self.send_limiters.lock().unwrap_or_else(|e| e.into_inner());
        let lim = map.touch(key);
        let seq = lim.next_attempt_seq.max(persisted_count).saturating_add(1);
        lim.next_attempt_seq = seq;
        seq
    }

    fn record_limiter_sent(
        &self,
        key: &str,
        kind: ScopeSendKind,
        is_milestone: bool,
        content_hash: String,
        now_ms: i64,
    ) {
        let mut map = self.send_limiters.lock().unwrap_or_else(|e| e.into_inner());
        let lim = map.touch(key);
        if kind == ScopeSendKind::Notice {
            lim.notice_sent_at.insert(content_hash, now_ms);
        } else {
            lim.seen_content_hashes.insert(content_hash);
            if is_milestone {
                lim.last_milestone_at_ms = Some(now_ms);
            }
        }
    }

    /// Sends a mid-turn progress message or final reply for the active running turn of
    /// `(ws, scope_hash)` at `expected_generation`.
    #[allow(clippy::too_many_arguments)]
    pub async fn scope_send(
        &self,
        ch: &Channels,
        ws: &str,
        scope_hash: &str,
        expected_generation: i64,
        session_id: &str,
        req: ScopeSendRequest,
        now_ms: i64,
    ) -> Result<ScopeSendOutcome, String> {
        let text = req.text.trim();
        if text.is_empty() {
            return Err("`text` must not be empty or whitespace.".to_string());
        }
        let turn_id = match load_initial_scope_send_target(
            self,
            ch,
            ws,
            scope_hash,
            expected_generation,
            session_id,
        )? {
            InitialSendTarget::ForegroundTurn(turn_id) => turn_id,
            InitialSendTarget::Promoted {
                task_id,
                task_generation,
            } => {
                return self
                    .scope_send_for_promoted_task(
                        ch,
                        ws,
                        scope_hash,
                        &task_id,
                        task_generation,
                        session_id,
                        req,
                        now_ms,
                    )
                    .await;
            }
            InitialSendTarget::StaleGeneration => return Ok(ScopeSendOutcome::StaleGeneration),
            InitialSendTarget::NotRunning => return Ok(ScopeSendOutcome::NotRunning),
        };

        // Immediately coalesce non-final milestones while another disclosure check is in flight
        // for this turn instead of queueing behind a potentially slow check.
        if req.kind == ScopeSendKind::Milestone
            && !req.is_final
            && self.is_turn_disclosure_in_flight(&turn_id)
        {
            return Ok(ScopeSendOutcome::Coalesced);
        }

        let turn_lock = self.send_lock(&turn_id);
        let send_guard = turn_lock.lock().await;

        let settling_guard = if req.is_final {
            match self.try_begin_settling(&turn_id) {
                Some(guard) => Some(guard),
                None => return Ok(ScopeSendOutcome::AlreadyFinal),
            }
        } else {
            None
        };

        let (scope, turn, role_check) = ch
            .store()
            .read(|r| -> steve_store::Result<_> {
                let scope = conversation_scopes::get(r, ws, scope_hash)?;
                let turn = conversation_scopes::get_turn(r, ws, &turn_id)?;
                let check = match scope.as_ref() {
                    Some(scope) => verify_foreground_session_in(
                        self,
                        r,
                        ws,
                        scope_hash,
                        expected_generation,
                        &turn_id,
                        scope,
                        session_id,
                    )?,
                    None => ForegroundSessionCheck::NotRunning,
                };
                Ok((scope, turn, check))
            })
            .map_err(|e| format!("Failed to reload scope turn state: {e}"))?;
        match role_check {
            ForegroundSessionCheck::ForegroundMatch => {}
            ForegroundSessionCheck::Promoted {
                task_id,
                task_generation,
            } => {
                // Release turn guards strictly in reverse order before acquiring the task lock.
                drop(settling_guard);
                drop(send_guard);
                return self
                    .scope_send_for_promoted_task(
                        ch,
                        ws,
                        scope_hash,
                        &task_id,
                        task_generation,
                        session_id,
                        req,
                        now_ms,
                    )
                    .await;
            }
            ForegroundSessionCheck::StaleGeneration => {
                return Ok(ScopeSendOutcome::StaleGeneration);
            }
            ForegroundSessionCheck::NotRunning => return Ok(ScopeSendOutcome::NotRunning),
        }
        let (Some(scope), Some(turn)) = (scope, turn) else {
            return Ok(ScopeSendOutcome::NotRunning);
        };
        if scope.effective_state() != ScopeState::Open
            || scope.generation != expected_generation
            || turn.generation != expected_generation
            || self.is_turn_cancelled(ws, scope_hash, &turn_id, expected_generation)
        {
            return Ok(ScopeSendOutcome::StaleGeneration);
        }
        if turn.final_sent {
            return Ok(ScopeSendOutcome::AlreadyFinal);
        }
        if turn.status != TurnStatus::Running {
            return Ok(ScopeSendOutcome::NotRunning);
        }

        let is_milestone = req.kind == ScopeSendKind::Milestone && !req.is_final;
        if turn.sent_message_count >= MAX_MESSAGES_PER_TURN {
            return Ok(ScopeSendOutcome::MessageLimitReached {
                limit: MAX_MESSAGES_PER_TURN,
            });
        }
        if is_milestone && turn.milestone_count >= DEFAULT_MAX_MILESTONES_PER_TURN {
            return Ok(ScopeSendOutcome::MilestoneLimitReached {
                limit: DEFAULT_MAX_MILESTONES_PER_TURN,
            });
        }

        let content_hash = sha256_hex(text);
        let disclosure_budget = if req.is_final {
            SCOPE_DISCLOSURE_CHECK_TIMEOUT
        } else {
            match self.check_non_final_limiter(
                &turn_id,
                req.kind,
                is_milestone,
                &content_hash,
                now_ms,
            ) {
                Ok(budget) => budget,
                Err(outcome) => return Ok(outcome),
            }
        };

        let Some(connection_id) = scope.connection_id.as_deref() else {
            return Err("Conversation scope has no bound channel connection.".to_string());
        };
        let Some((space, trigger_ext, audience_said)) =
            load_scope_surface_target(ch, ws, &scope, &turn.trigger_message_id)
                .map_err(|e| format!("Failed to resolve scope channel target: {e}"))?
        else {
            return Ok(ScopeSendOutcome::NotRunning);
        };
        let requester_mention = if req.mention_requester {
            ch.store()
                .read(|r| resolve_message_requester(r, ws, &turn.trigger_message_id))
                .map_err(|e| format!("Failed to inspect requester identity: {e}"))?
                .0
        } else {
            None
        };
        let effective_ext = trigger_ext.or_else(|| turn.trigger_external_id.clone());
        let next_seq = turn.sent_message_count.saturating_add(1);
        let stage = if req.is_final {
            "scope_final"
        } else {
            "scope_mid_turn"
        };

        let in_flight_flag = self.turn_disclosure_flag(&turn_id);
        in_flight_flag.store(true, Ordering::Release);
        let in_flight_guard = InFlightDisclosureGuard {
            flag: in_flight_flag,
        };
        let started_instant = Instant::now();
        let verdict = disclosure::check_cumulative_disclosure_with_budget(
            ch,
            ws,
            connection_id,
            &space.id,
            scope_hash,
            expected_generation,
            stage,
            disclosure_budget,
            text,
            audience_said,
            now_ms,
        )
        .await;
        let elapsed_ms = i64::try_from(started_instant.elapsed().as_millis()).unwrap_or(i64::MAX);
        drop(in_flight_guard);
        if !req.is_final {
            self.add_turn_disclosure_elapsed_ms(&turn_id, elapsed_ms);
        }

        let op_id = draft_op_id_for_send(&turn_id, next_seq, req.is_final);
        match verdict {
            DisclosureDecision::AbortStaleGeneration => {
                return Ok(ScopeSendOutcome::StaleGeneration);
            }
            DisclosureDecision::Draft { reason } => {
                let (_msg_id, decision_id) = persist_scope_draft(
                    ch,
                    ws,
                    connection_id,
                    &space,
                    &scope,
                    &turn.trigger_message_id,
                    effective_ext,
                    &op_id,
                    text,
                    now_ms,
                )
                .map_err(|e| format!("Failed to persist fail-closed draft: {e}"))?;
                if req.is_final {
                    let _ = ch
                        .store()
                        .write(|w| {
                            conversation_scopes::try_record_turn_send(
                                w,
                                ws,
                                &turn_id,
                                expected_generation,
                                false,
                                true,
                                MAX_MESSAGES_PER_TURN,
                                DEFAULT_MAX_MILESTONES_PER_TURN,
                                Some(now_ms),
                            )
                        })
                        .map_err(|e| format!("Failed to lock drafted final turn state: {e}"))?;
                }
                return Ok(ScopeSendOutcome::BlockedByDisclosure {
                    reason,
                    decision_id,
                });
            }
            DisclosureDecision::Allow => {}
        }

        let pre_send_role = ch
            .store()
            .read(|r| -> steve_store::Result<ForegroundSessionCheck> {
                let Some(live_scope) = conversation_scopes::get(r, ws, scope_hash)? else {
                    return Ok(ForegroundSessionCheck::NotRunning);
                };
                verify_foreground_session_in(
                    self,
                    r,
                    ws,
                    scope_hash,
                    expected_generation,
                    &turn_id,
                    &live_scope,
                    session_id,
                )
            })
            .map_err(|e| format!("Failed to verify scope session role: {e}"))?;
        match pre_send_role {
            ForegroundSessionCheck::ForegroundMatch => {}
            ForegroundSessionCheck::Promoted {
                task_id,
                task_generation,
            } => {
                // Release turn guards strictly in reverse order before acquiring the task lock.
                drop(settling_guard);
                drop(send_guard);
                return self
                    .scope_send_for_promoted_task(
                        ch,
                        ws,
                        scope_hash,
                        &task_id,
                        task_generation,
                        session_id,
                        req,
                        now_ms,
                    )
                    .await;
            }
            ForegroundSessionCheck::StaleGeneration => {
                return Ok(ScopeSendOutcome::StaleGeneration);
            }
            ForegroundSessionCheck::NotRunning => return Ok(ScopeSendOutcome::NotRunning),
        }
        let still_ok =
            verify_turn_still_dispatchable(self, ch, ws, scope_hash, &turn_id, expected_generation)
                .map_err(|e| format!("Failed to verify scope turn state: {e}"))?;
        if !still_ok {
            return Ok(ScopeSendOutcome::StaleGeneration);
        }

        let attempt_seq = self.next_send_attempt_seq(&turn_id, turn.sent_message_count);
        let idempotency_base = format!("scope_turn:{turn_id}:msg:{attempt_seq}");
        let (message_id, chunks) = match send_chunked_scope_message(
            ch,
            ws,
            connection_id,
            &space,
            &scope,
            &turn.trigger_message_id,
            effective_ext.as_deref(),
            None,
            requester_mention.as_ref(),
            &idempotency_base,
            text,
            now_ms,
        )
        .await
        {
            Ok(pair) => pair,
            Err(ChunkSendError::DriverUnavailable) => {
                let (_msg_id, decision_id) = persist_scope_draft(
                    ch,
                    ws,
                    connection_id,
                    &space,
                    &scope,
                    &turn.trigger_message_id,
                    effective_ext,
                    &op_id,
                    text,
                    now_ms,
                )
                .map_err(|e| format!("Failed to persist fail-closed draft: {e}"))?;
                if req.is_final {
                    let _ = ch
                        .store()
                        .write(|w| {
                            conversation_scopes::try_record_turn_send(
                                w,
                                ws,
                                &turn_id,
                                expected_generation,
                                false,
                                true,
                                MAX_MESSAGES_PER_TURN,
                                DEFAULT_MAX_MILESTONES_PER_TURN,
                                Some(now_ms),
                            )
                        })
                        .map_err(|e| format!("Failed to lock drafted final turn state: {e}"))?;
                }
                return Ok(ScopeSendOutcome::BlockedByDisclosure {
                    reason: "driver_unavailable",
                    decision_id,
                });
            }
            Err(ChunkSendError::WriteGateBlocked(err)) => {
                tracing::warn!(
                    ws,
                    scope_hash,
                    turn_id,
                    "scope_send message blocked by write gate: {err}"
                );
                let (_msg_id, decision_id) = persist_scope_draft(
                    ch,
                    ws,
                    connection_id,
                    &space,
                    &scope,
                    &turn.trigger_message_id,
                    effective_ext,
                    &op_id,
                    text,
                    now_ms,
                )
                .map_err(|e| format!("Failed to persist fail-closed draft: {e}"))?;
                if req.is_final {
                    let _ = ch
                        .store()
                        .write(|w| {
                            conversation_scopes::try_record_turn_send(
                                w,
                                ws,
                                &turn_id,
                                expected_generation,
                                false,
                                true,
                                MAX_MESSAGES_PER_TURN,
                                DEFAULT_MAX_MILESTONES_PER_TURN,
                                Some(now_ms),
                            )
                        })
                        .map_err(|e| format!("Failed to lock drafted final turn state: {e}"))?;
                }
                return Ok(ScopeSendOutcome::BlockedByDisclosure {
                    reason: "write_gate_blocked",
                    decision_id,
                });
            }
            Err(ChunkSendError::SendFailed(err)) => {
                return Err(format!("Failed to deliver scope message: {err}"));
            }
        };

        let recorded = ch
            .store()
            .write(|w| {
                let out = conversation_scopes::try_record_turn_send(
                    w,
                    ws,
                    &turn_id,
                    expected_generation,
                    is_milestone,
                    req.is_final,
                    MAX_MESSAGES_PER_TURN,
                    DEFAULT_MAX_MILESTONES_PER_TURN,
                    Some(now_ms),
                )?;
                if out == RecordTurnSendOutcome::Recorded {
                    let _ = conversation_scopes::touch_activity(w, ws, scope_hash, now_ms)?;
                }
                Ok::<_, steve_store::StoreError>(out)
            })
            .map_err(|e| format!("Failed to record scope turn send: {e}"))?;

        match recorded {
            RecordTurnSendOutcome::Recorded => {
                self.record_limiter_sent(&turn_id, req.kind, is_milestone, content_hash, now_ms);
                Ok(ScopeSendOutcome::Sent {
                    message_id,
                    chunks,
                    seq: next_seq,
                    is_final: req.is_final,
                })
            }
            RecordTurnSendOutcome::AlreadyFinal => Ok(ScopeSendOutcome::AlreadyFinal),
            RecordTurnSendOutcome::MessageLimitReached => {
                Ok(ScopeSendOutcome::MessageLimitReached {
                    limit: MAX_MESSAGES_PER_TURN,
                })
            }
            RecordTurnSendOutcome::MilestoneLimitReached => {
                Ok(ScopeSendOutcome::MilestoneLimitReached {
                    limit: DEFAULT_MAX_MILESTONES_PER_TURN,
                })
            }
            RecordTurnSendOutcome::NotRunning => Ok(ScopeSendOutcome::NotRunning),
            RecordTurnSendOutcome::StaleGeneration => Ok(ScopeSendOutcome::StaleGeneration),
        }
    }

    /// Sends a mid-task update or final reply on behalf of a promoted background `research` task,
    /// reusing the same per-key limiter, chunked write-gate sender, and strict lock order
    /// (`send_lock(task_key)` -> `try_begin_settling(task_key)`) as [`Self::scope_send`], while
    /// checking cumulative effective task knowledge across `/new` resets (#1276).
    #[allow(clippy::too_many_arguments)]
    pub async fn scope_send_for_promoted_task(
        &self,
        ch: &Channels,
        ws: &str,
        scope_hash: &str,
        task_id: &str,
        expected_task_generation: i64,
        session_id: &str,
        req: ScopeSendRequest,
        now_ms: i64,
    ) -> Result<ScopeSendOutcome, String> {
        let text = req.text.trim();
        if text.is_empty() {
            return Err("`text` must not be empty or whitespace.".to_string());
        }
        let task_key = task_settling_key(task_id);
        let is_milestone = req.kind == ScopeSendKind::Milestone && !req.is_final;
        if is_milestone && self.is_turn_disclosure_in_flight(&task_key) {
            return Ok(ScopeSendOutcome::Coalesced);
        }

        let lock = self.send_lock(&task_key);
        let _send_guard = lock.lock().await;
        let _settling_guard = if req.is_final {
            match self.try_begin_settling(&task_key) {
                Some(guard) => Some(guard),
                None => return Ok(ScopeSendOutcome::AlreadyFinal),
            }
        } else {
            None
        };

        let (scope, task) = match ch
            .store()
            .read(|r| -> steve_store::Result<_> {
                Ok((
                    conversation_scopes::get(r, ws, scope_hash)?,
                    conversation_scopes::get_task(r, ws, task_id)?,
                ))
            })
            .map_err(|e| format!("Failed to load promoted scope task state: {e}"))?
        {
            (Some(scope), Some(task)) => (scope, task),
            _ => return Ok(ScopeSendOutcome::NotRunning),
        };
        if task.scope_hash != scope_hash
            || task.task_kind != ScopeTaskKind::Research
            || task.session_id.as_deref() != Some(session_id)
        {
            return Ok(ScopeSendOutcome::NotRunning);
        }
        if task.generation != expected_task_generation
            || scope.effective_state() != ScopeState::Open
            || scope.generation < task.generation
        {
            return Ok(ScopeSendOutcome::StaleGeneration);
        }
        if task.result_delivered_at.is_some() {
            return Ok(ScopeSendOutcome::AlreadyFinal);
        }
        if task.status != ScopeTaskStatus::Running {
            return Ok(ScopeSendOutcome::NotRunning);
        }
        if !req.is_final && task.milestone_count >= DEFAULT_MAX_APPENDS_PER_TASK {
            return Ok(ScopeSendOutcome::MilestoneLimitReached {
                limit: DEFAULT_MAX_APPENDS_PER_TASK,
            });
        }

        let content_hash = sha256_hex(text);
        let disclosure_budget = if req.is_final {
            SCOPE_DISCLOSURE_CHECK_TIMEOUT
        } else {
            match self.check_non_final_limiter(
                &task_key,
                req.kind,
                is_milestone,
                &content_hash,
                now_ms,
            ) {
                Ok(budget) => budget,
                Err(outcome) => return Ok(outcome),
            }
        };

        let Some(connection_id) = scope.connection_id.as_deref() else {
            return Err("Conversation scope has no bound channel connection.".to_string());
        };
        let Some((space, trigger_ext, audience_said)) =
            load_scope_surface_target(ch, ws, &scope, &task.trigger_message_id)
                .map_err(|e| format!("Failed to resolve scope channel target: {e}"))?
        else {
            return Ok(ScopeSendOutcome::NotRunning);
        };
        let requester_mention = if req.mention_requester {
            ch.store()
                .read(|r| resolve_message_requester(r, ws, &task.trigger_message_id))
                .map_err(|e| format!("Failed to inspect requester identity: {e}"))?
                .0
        } else {
            None
        };
        let effective_ext = trigger_ext.or_else(|| task.trigger_external_id.clone());
        let next_seq = task.milestone_count.saturating_add(1);
        let stage = if req.is_final {
            "scope_task_terminal"
        } else {
            "scope_mid_turn"
        };

        let in_flight_flag = self.turn_disclosure_flag(&task_key);
        in_flight_flag.store(true, Ordering::Release);
        let in_flight_guard = InFlightDisclosureGuard {
            flag: in_flight_flag,
        };
        let started_instant = Instant::now();
        let verdict = disclosure::check_effective_task_disclosure_with_budget(
            ch,
            ws,
            connection_id,
            &space.id,
            scope_hash,
            task_id,
            stage,
            disclosure_budget,
            text,
            audience_said,
            now_ms,
        )
        .await;
        let elapsed_ms = i64::try_from(started_instant.elapsed().as_millis()).unwrap_or(i64::MAX);
        drop(in_flight_guard);
        if !req.is_final {
            self.add_turn_disclosure_elapsed_ms(&task_key, elapsed_ms);
        }

        let op_id = if req.is_final {
            format!("scope_task:{task_id}:draft")
        } else {
            format!("scope_task:{task_id}:msg:{next_seq}:draft")
        };
        let persist_and_lock_draft = |reason: &'static str, ext: Option<String>| {
            let (_msg_id, decision_id) = persist_scope_draft(
                ch,
                ws,
                connection_id,
                &space,
                &scope,
                &task.trigger_message_id,
                ext,
                &op_id,
                text,
                now_ms,
            )
            .map_err(|e| format!("Failed to persist fail-closed draft: {e}"))?;
            if req.is_final {
                let _ = ch
                    .store()
                    .write(|w| {
                        conversation_scopes::try_mark_task_final_delivered(w, ws, task_id, now_ms)
                    })
                    .map_err(|e| format!("Failed to mark drafted final task state: {e}"))?;
            }
            Ok(ScopeSendOutcome::BlockedByDisclosure {
                reason,
                decision_id,
            })
        };

        match verdict {
            DisclosureDecision::AbortStaleGeneration => {
                return Ok(ScopeSendOutcome::StaleGeneration);
            }
            DisclosureDecision::Draft { reason } => {
                return persist_and_lock_draft(reason, effective_ext);
            }
            DisclosureDecision::Allow => {}
        }

        let recheck = ch
            .store()
            .read(|r| -> steve_store::Result<_> {
                Ok((
                    conversation_scopes::get(r, ws, scope_hash)?,
                    conversation_scopes::get_task(r, ws, task_id)?,
                ))
            })
            .map_err(|e| format!("Failed to verify promoted scope task state: {e}"))?;
        match recheck {
            (Some(s), Some(t))
                if s.effective_state() == ScopeState::Open
                    && s.generation >= t.generation
                    && t.generation == expected_task_generation
                    && t.scope_hash == scope_hash
                    && t.task_kind == ScopeTaskKind::Research
                    && t.session_id.as_deref() == Some(session_id) =>
            {
                if t.result_delivered_at.is_some() {
                    return Ok(ScopeSendOutcome::AlreadyFinal);
                }
                if t.status != ScopeTaskStatus::Running {
                    return Ok(ScopeSendOutcome::NotRunning);
                }
            }
            _ => return Ok(ScopeSendOutcome::StaleGeneration),
        }

        let attempt_seq = self.next_send_attempt_seq(&task_key, task.milestone_count);
        let idempotency_base = format!("scope_task:{task_id}:msg:{attempt_seq}");
        let (message_id, chunks) = match send_chunked_scope_message(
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
            text,
            now_ms,
        )
        .await
        {
            Ok(pair) => pair,
            Err(ChunkSendError::DriverUnavailable) => {
                return persist_and_lock_draft("driver_unavailable", effective_ext);
            }
            Err(ChunkSendError::WriteGateBlocked(err)) => {
                tracing::warn!(
                    ws,
                    scope_hash,
                    task_id,
                    "promoted scope task send blocked by write gate: {err}"
                );
                return persist_and_lock_draft("write_gate_blocked", effective_ext);
            }
            Err(ChunkSendError::SendFailed(err)) => {
                return Err(format!(
                    "Failed to deliver promoted scope task message: {err}"
                ));
            }
        };

        let updated = ch
            .store()
            .write(|w| {
                let ok = if req.is_final {
                    conversation_scopes::try_mark_task_final_delivered(w, ws, task_id, now_ms)?
                } else {
                    conversation_scopes::try_increment_task_milestone(
                        w,
                        ws,
                        task_id,
                        DEFAULT_MAX_APPENDS_PER_TASK,
                        now_ms,
                    )?
                };
                if ok {
                    let _ = conversation_scopes::touch_activity(w, ws, scope_hash, now_ms)?;
                }
                Ok::<_, steve_store::StoreError>(ok)
            })
            .map_err(|e| format!("Failed to persist promoted scope task send state: {e}"))?;

        if !updated {
            return Ok(if req.is_final {
                ScopeSendOutcome::AlreadyFinal
            } else {
                ScopeSendOutcome::MilestoneLimitReached {
                    limit: DEFAULT_MAX_APPENDS_PER_TASK,
                }
            });
        }
        self.record_limiter_sent(&task_key, req.kind, is_milestone, content_hash, now_ms);
        if req.is_final
            && let Err(err) = super::promote::queue_promoted_task_summary_if_same_gen(
                self,
                ch,
                ws,
                &task,
                "completed",
                text,
            )
        {
            tracing::warn!(
                ws,
                scope_hash,
                task_id,
                "failed to queue pending summary after promoted task final send: {err}"
            );
        }
        drop(_settling_guard);
        drop(_send_guard);
        Ok(ScopeSendOutcome::Sent {
            message_id,
            chunks,
            seq: next_seq,
            is_final: req.is_final,
        })
    }
}
