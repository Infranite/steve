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
    self, ConversationScope, RecordTurnSendOutcome, ScopeState, ScopeTurn, TurnStatus,
};
use steve_types::{
    DEFAULT_MAX_MILESTONES_PER_TURN, MAX_MESSAGES_PER_TURN, TURN_DISCLOSURE_TOTAL_BUDGET_MS,
};

use super::disclosure::{self, DisclosureDecision};
use super::queue::verify_turn_still_dispatchable;
use super::tasks::{
    ChunkSendError, persist_scope_draft, resolve_message_requester, send_chunked_scope_message,
    sha256_hex,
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

fn load_open_running_turn(
    ch: &Channels,
    ws: &str,
    scope_hash: &str,
    expected_generation: i64,
) -> Result<Option<(ConversationScope, ScopeTurn)>, String> {
    ch.store()
        .read(|r| -> steve_store::Result<_> {
            let Some(scope) = conversation_scopes::get(r, ws, scope_hash)? else {
                return Ok(None);
            };
            if scope.effective_state() != ScopeState::Open
                || scope.generation != expected_generation
            {
                return Ok(None);
            }
            let running = conversation_scopes::list_turns_by_scope_status(
                r,
                ws,
                scope_hash,
                TurnStatus::Running,
                Some(expected_generation),
                1,
            )?;
            Ok(running.into_iter().next().map(|turn| (scope, turn)))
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
    /// Sends a mid-turn progress message or final reply for the active running turn of
    /// `(ws, scope_hash)` at `expected_generation`.
    #[allow(clippy::too_many_arguments)]
    pub async fn scope_send(
        &self,
        ch: &Channels,
        ws: &str,
        scope_hash: &str,
        expected_generation: i64,
        req: ScopeSendRequest,
        now_ms: i64,
    ) -> Result<ScopeSendOutcome, String> {
        let text = req.text.trim();
        if text.is_empty() {
            return Err("`text` must not be empty or whitespace.".to_string());
        }
        let Some((_initial_scope, initial_turn)) =
            load_open_running_turn(ch, ws, scope_hash, expected_generation)?
        else {
            return Ok(ScopeSendOutcome::NotRunning);
        };
        let turn_id = initial_turn.id;

        // Immediately coalesce non-final milestones while another disclosure check is in flight
        // for this turn instead of queueing behind a potentially slow check.
        if req.kind == ScopeSendKind::Milestone
            && !req.is_final
            && self.is_turn_disclosure_in_flight(&turn_id)
        {
            return Ok(ScopeSendOutcome::Coalesced);
        }

        let turn_lock = self.send_lock(&turn_id);
        let _send_guard = turn_lock.lock().await;

        let _settling_guard = if req.is_final {
            match self.try_begin_settling(&turn_id) {
                Some(guard) => Some(guard),
                None => return Ok(ScopeSendOutcome::AlreadyFinal),
            }
        } else {
            None
        };

        let (scope, turn) = match ch
            .store()
            .read(|r| -> steve_store::Result<_> {
                Ok((
                    conversation_scopes::get(r, ws, scope_hash)?,
                    conversation_scopes::get_turn(r, ws, &turn_id)?,
                ))
            })
            .map_err(|e| format!("Failed to reload scope turn state: {e}"))?
        {
            (Some(scope), Some(turn)) => (scope, turn),
            _ => return Ok(ScopeSendOutcome::NotRunning),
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
            let map = self.send_limiters.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(lim) = map.get(&turn_id) {
                if req.kind == ScopeSendKind::Notice {
                    if let Some(&prev) = lim.notice_sent_at.get(&content_hash) {
                        let elapsed = now_ms.saturating_sub(prev);
                        if elapsed < THREAD_APPEND_SAME_ERROR_COOLDOWN_MS {
                            return Ok(ScopeSendOutcome::CooldownActive {
                                retry_after_ms: THREAD_APPEND_SAME_ERROR_COOLDOWN_MS - elapsed,
                            });
                        }
                    }
                } else {
                    if lim.seen_content_hashes.contains(&content_hash) {
                        return Ok(ScopeSendOutcome::Deduped);
                    }
                    if is_milestone && let Some(prev) = lim.last_milestone_at_ms {
                        let elapsed = now_ms.saturating_sub(prev);
                        if elapsed < THREAD_APPEND_MILESTONE_COOLDOWN_MS {
                            return Ok(ScopeSendOutcome::CooldownActive {
                                retry_after_ms: THREAD_APPEND_MILESTONE_COOLDOWN_MS - elapsed,
                            });
                        }
                    }
                }
                let elapsed_u64 =
                    u64::try_from(lim.disclosure_elapsed_ms.max(0)).unwrap_or(u64::MAX);
                if elapsed_u64 >= TURN_DISCLOSURE_TOTAL_BUDGET_MS {
                    return Ok(ScopeSendOutcome::DeferredBudget);
                }
                let remaining_ms = TURN_DISCLOSURE_TOTAL_BUDGET_MS.saturating_sub(elapsed_u64);
                Duration::from_millis(remaining_ms).min(SCOPE_DISCLOSURE_CHECK_TIMEOUT)
            } else {
                SCOPE_DISCLOSURE_CHECK_TIMEOUT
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

        let still_ok =
            verify_turn_still_dispatchable(self, ch, ws, scope_hash, &turn_id, expected_generation)
                .map_err(|e| format!("Failed to verify scope turn state: {e}"))?;
        if !still_ok {
            return Ok(ScopeSendOutcome::StaleGeneration);
        }

        let attempt_seq = {
            let mut map = self.send_limiters.lock().unwrap_or_else(|e| e.into_inner());
            let lim = map.touch(&turn_id);
            let seq = lim
                .next_attempt_seq
                .max(turn.sent_message_count)
                .saturating_add(1);
            lim.next_attempt_seq = seq;
            seq
        };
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
                let mut map = self.send_limiters.lock().unwrap_or_else(|e| e.into_inner());
                let lim = map.touch(&turn_id);
                if req.kind == ScopeSendKind::Notice {
                    lim.notice_sent_at.insert(content_hash, now_ms);
                } else {
                    lim.seen_content_hashes.insert(content_hash);
                    if is_milestone {
                        lim.last_milestone_at_ms = Some(now_ms);
                    }
                }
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
}
