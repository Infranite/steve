//! Fail-closed cumulative foreground disclosure accounting and post-check TOCTOU verification
//! for persistent IM conversation scopes (#1267).
//!
//! Async calls to [`steve_modules::outbound::check`] execute strictly outside any SQLite/Postgres
//! transaction and outside every per-scope mutex, bounded by [`SCOPE_DISCLOSURE_CHECK_TIMEOUT`].

use std::time::Duration;

use steve_modules::outbound::{Audience, CheckCx, KnowledgeUse, Verdict};
use steve_store::Store;
use steve_store::StoreError;
use steve_store::channel_spaces::rows as space_rows;
use steve_store::conversation_scopes::{
    self, LiveScopeSessionState, RecordKnowledgeOutcome, ScopeSessionRole, ScopeState,
    ScopeTaskStatus, StoredScopeKnowledge,
};
use steve_types::ScopeKnowledgeRecord;

use super::{SCOPE_DISCLOSURE_CHECK_TIMEOUT, record_disclosure_verdict};
use crate::{ChannelResult, Channels, bindings};

/// Outcome of persisting one foreground [`KnowledgeUse`] record for an active scope turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForegroundKnowledgeDecision {
    /// Entry inserted or deduplicated within the active generation budget.
    Continue,
    /// Generation knowledge cap (`MAX_KNOWLEDGE_RECORDS_PER_GENERATION`) reached; the turn may
    /// complete, and final outbound disclosure in non-private spaces will fail closed to draft.
    Truncated,
    /// The scope's generation advanced concurrently (for example due to `/new`). The caller must
    /// abort outbound delivery immediately instead of sending with unaccounted knowledge.
    AbortStaleGeneration,
}

/// Outcome of atomically re-validating a scope session's live role and persisting one
/// [`KnowledgeUse`] record inside a single write transaction (#1276).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveScopeKnowledgeDecision {
    /// Entry inserted or deduplicated within the active foreground or promoted research task cap.
    Continue,
    /// Knowledge cap reached; subsequent non-private disclosure checks fail closed to draft.
    Truncated,
    /// The scope's foreground generation advanced concurrently before the read completed.
    StaleForegroundGeneration,
    /// The session is no longer an active foreground or running promoted research binding;
    /// withhold the tool output without aborting the live foreground scope generation.
    Withheld { reason: &'static str },
}

/// Decision returned by [`check_cumulative_disclosure`] prior to emitting a final scope reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisclosureDecision {
    /// Verified private owner-only audience or passed cumulative disclosure with clean TOCTOU re-read.
    Allow,
    /// Fail-closed: persist a pending approval draft and mark the turn `TurnStatus::Drafted`.
    Draft { reason: &'static str },
    /// The scope vanished or moved to a newer generation; drop delivery and mark the turn cancelled.
    AbortStaleGeneration,
}

/// Persists `knowledge` onto `(ws, scope_hash, generation)` using the shared bidirectional
/// `From<&KnowledgeUse> for ScopeKnowledgeRecord` contract, mapping stale-generation `Conflict` to
/// [`ForegroundKnowledgeDecision::AbortStaleGeneration`].
pub fn record_foreground_knowledge_entry(
    store: &Store,
    ws: &str,
    scope_hash: &str,
    generation: i64,
    knowledge: &KnowledgeUse,
    now_ms: i64,
) -> ChannelResult<ForegroundKnowledgeDecision> {
    let record = ScopeKnowledgeRecord::from(knowledge);
    let outcome = store.write(|w| {
        conversation_scopes::record_foreground_knowledge(
            w, ws, scope_hash, generation, &record, now_ms,
        )
    });
    match outcome {
        Ok(RecordKnowledgeOutcome::Inserted { .. } | RecordKnowledgeOutcome::Duplicate { .. }) => {
            Ok(ForegroundKnowledgeDecision::Continue)
        }
        Ok(RecordKnowledgeOutcome::Truncated) => {
            record_disclosure_verdict("foreground_record", "knowledge_truncated");
            Ok(ForegroundKnowledgeDecision::Truncated)
        }
        Err(StoreError::Conflict(_)) => {
            record_disclosure_verdict("foreground_record", "stale_generation");
            Ok(ForegroundKnowledgeDecision::AbortStaleGeneration)
        }
        Err(err) => Err(err.into()),
    }
}

const TX_ERR_FOREGROUND_STALE: &str = "scope_foreground_stale";
const TX_ERR_TASK_NOT_RUNNING: &str = "scope_task_not_running";
const TX_ERR_ROLE_SHIFTED: &str = "scope_session_role_shifted";
const TX_ERR_SESSION_INACTIVE: &str = "scope_session_inactive";
const LIVE_KNOWLEDGE_ROLE_RETRY_LIMIT: usize = 2;

/// Re-validates `session_id`'s live scope role and persists `knowledge` into the matching pool
/// (foreground generation pool or promoted background `research` task pool) inside a single write
/// transaction. Rolls back and retries once if a concurrent promotion moves the session from
/// foreground to promoted research before the scope lock is acquired under `READ COMMITTED`.
pub fn record_live_scope_knowledge_entry(
    store: &Store,
    ws: &str,
    session_id: &str,
    knowledge: &KnowledgeUse,
    now_ms: i64,
) -> ChannelResult<LiveScopeKnowledgeDecision> {
    enum TxOutcome {
        ForegroundContinue,
        ForegroundTruncated,
        TaskContinue,
        TaskTruncated,
        StaleForeground,
        Withheld(&'static str),
    }

    let record = ScopeKnowledgeRecord::from(knowledge);
    for _ in 0..LIVE_KNOWLEDGE_ROLE_RETRY_LIMIT {
        let outcome = store.write(|w| {
            match conversation_scopes::validate_live_scope_session_in(w, ws, session_id)? {
                LiveScopeSessionState::Active {
                    binding,
                    role: ScopeSessionRole::Foreground,
                    ..
                } => {
                    let recorded = conversation_scopes::record_foreground_knowledge(
                        w,
                        ws,
                        &binding.scope_hash,
                        binding.generation,
                        &record,
                        now_ms,
                    )
                    .map_err(|err| match err {
                        StoreError::Conflict(_) => {
                            StoreError::Conflict(TX_ERR_FOREGROUND_STALE.into())
                        }
                        other => other,
                    })?;
                    // Re-verify while holding the L2 scope row lock acquired above so a promotion
                    // committing concurrently in the same generation rolls back and retries onto the
                    // promoted task pool instead of polluting foreground knowledge.
                    match conversation_scopes::validate_live_scope_session_in(w, ws, session_id)? {
                        LiveScopeSessionState::Active {
                            binding: post,
                            role: ScopeSessionRole::Foreground,
                            ..
                        } if post.scope_hash == binding.scope_hash
                            && post.generation == binding.generation =>
                        {
                            Ok(match recorded {
                                RecordKnowledgeOutcome::Inserted { .. }
                                | RecordKnowledgeOutcome::Duplicate { .. } => {
                                    TxOutcome::ForegroundContinue
                                }
                                RecordKnowledgeOutcome::Truncated => TxOutcome::ForegroundTruncated,
                            })
                        }
                        LiveScopeSessionState::Active {
                            role: ScopeSessionRole::PromotedResearch { .. },
                            ..
                        } => Err(StoreError::Conflict(TX_ERR_ROLE_SHIFTED.into())),
                        LiveScopeSessionState::Denied {
                            reason: "scope_generation_stale",
                        } => Err(StoreError::Conflict(TX_ERR_FOREGROUND_STALE.into())),
                        LiveScopeSessionState::Active { .. }
                        | LiveScopeSessionState::Denied { .. }
                        | LiveScopeSessionState::NotScope => {
                            Err(StoreError::Conflict(TX_ERR_SESSION_INACTIVE.into()))
                        }
                    }
                }
                LiveScopeSessionState::Active {
                    role: ScopeSessionRole::PromotedResearch { task_id, .. },
                    ..
                } => {
                    let recorded = conversation_scopes::record_task_knowledge(
                        w, ws, &task_id, &record, now_ms,
                    )
                    .map_err(|err| match err {
                        StoreError::NotFound(_) | StoreError::Conflict(_) => {
                            StoreError::Conflict(TX_ERR_TASK_NOT_RUNNING.into())
                        }
                        other => other,
                    })?;
                    // Re-check task status while holding the L2 scope and L3 task locks acquired
                    // above so a concurrent stop/cancellation rolls back the insert and withholds
                    // the tool output.
                    let still_running = conversation_scopes::get_task(w, ws, &task_id)?
                        .is_some_and(|task| task.status == ScopeTaskStatus::Running);
                    if !still_running {
                        return Err(StoreError::Conflict(TX_ERR_TASK_NOT_RUNNING.into()));
                    }
                    Ok(match recorded {
                        RecordKnowledgeOutcome::Inserted { .. }
                        | RecordKnowledgeOutcome::Duplicate { .. } => TxOutcome::TaskContinue,
                        RecordKnowledgeOutcome::Truncated => TxOutcome::TaskTruncated,
                    })
                }
                LiveScopeSessionState::Denied {
                    reason: "scope_generation_stale",
                } => Ok(TxOutcome::StaleForeground),
                LiveScopeSessionState::Denied { reason } => Ok(TxOutcome::Withheld(reason)),
                LiveScopeSessionState::NotScope => Ok(TxOutcome::Withheld("not_scope")),
            }
        });
        match outcome {
            Ok(TxOutcome::ForegroundContinue | TxOutcome::TaskContinue) => {
                return Ok(LiveScopeKnowledgeDecision::Continue);
            }
            Ok(TxOutcome::ForegroundTruncated) => {
                record_disclosure_verdict("foreground_record", "knowledge_truncated");
                return Ok(LiveScopeKnowledgeDecision::Truncated);
            }
            Ok(TxOutcome::TaskTruncated) => {
                record_disclosure_verdict("task_record", "knowledge_truncated");
                return Ok(LiveScopeKnowledgeDecision::Truncated);
            }
            Ok(TxOutcome::StaleForeground) => {
                record_disclosure_verdict("foreground_record", "stale_generation");
                return Ok(LiveScopeKnowledgeDecision::StaleForegroundGeneration);
            }
            Ok(TxOutcome::Withheld(reason)) => {
                record_disclosure_verdict("task_record", reason);
                return Ok(LiveScopeKnowledgeDecision::Withheld { reason });
            }
            Err(StoreError::Conflict(ref msg)) if msg == TX_ERR_ROLE_SHIFTED => continue,
            Err(StoreError::Conflict(ref msg)) if msg == TX_ERR_FOREGROUND_STALE => {
                record_disclosure_verdict("foreground_record", "stale_generation");
                return Ok(LiveScopeKnowledgeDecision::StaleForegroundGeneration);
            }
            Err(StoreError::Conflict(ref msg)) if msg == TX_ERR_TASK_NOT_RUNNING => {
                record_disclosure_verdict("task_record", "task_not_running");
                return Ok(LiveScopeKnowledgeDecision::Withheld {
                    reason: "scope_task_not_running",
                });
            }
            Err(StoreError::Conflict(ref msg)) if msg == TX_ERR_SESSION_INACTIVE => {
                record_disclosure_verdict("foreground_record", "session_inactive");
                return Ok(LiveScopeKnowledgeDecision::Withheld {
                    reason: "session_inactive",
                });
            }
            Err(err) => return Err(err.into()),
        }
    }
    record_disclosure_verdict("task_record", "role_transition_contended");
    Ok(LiveScopeKnowledgeDecision::Withheld {
        reason: "role_transition_contended",
    })
}

struct PreparedCheckSnapshot {
    is_private: bool,
    owner: String,
    audience: Audience,
    knowledge: Vec<KnowledgeUse>,
    entry_hashes: Vec<String>,
}

enum SnapshotPrep {
    PrivateSkip,
    Stale,
    Draft(&'static str),
    Check(PreparedCheckSnapshot),
}

fn build_prepared_snapshot(
    r: &mut impl steve_store::Read,
    ws: &str,
    connection_id: &str,
    space_id: &str,
    rows: &[StoredScopeKnowledge],
    truncated: bool,
    now_ms: i64,
) -> steve_store::Result<SnapshotPrep> {
    let Some(space) = space_rows::get_in_workspace(r, ws, space_id)? else {
        return Ok(SnapshotPrep::Draft("space_missing"));
    };
    let is_private =
        crate::outbound_v2::gate::is_space_private_audience(r, ws, connection_id, &space, now_ms)?;
    if truncated {
        return Ok(SnapshotPrep::Draft("knowledge_truncated"));
    }
    if is_private && rows.is_empty() {
        return Ok(SnapshotPrep::PrivateSkip);
    }
    let Ok((account, _)) = bindings::connection_account(r, ws, connection_id) else {
        return Ok(SnapshotPrep::Draft("audience_unavailable"));
    };
    let Ok(owner) = crate::compose::owner_user(r, ws, connection_id) else {
        return Ok(SnapshotPrep::Draft("audience_unavailable"));
    };
    let audience = match crate::disclosure::space_audience(r, &space, &account, &owner, now_ms) {
        Ok(a) => a,
        Err(_) => return Ok(SnapshotPrep::Draft("audience_unavailable")),
    };
    let entry_hashes = rows.iter().map(|entry| entry.entry_hash.clone()).collect();
    let knowledge = rows
        .iter()
        .map(|entry| KnowledgeUse::from(&entry.record))
        .collect();
    Ok(SnapshotPrep::Check(PreparedCheckSnapshot {
        is_private,
        owner,
        audience,
        knowledge,
        entry_hashes,
    }))
}

#[allow(clippy::too_many_arguments)]
fn verify_audience_and_hashes(
    r: &mut impl steve_store::Read,
    ws: &str,
    connection_id: &str,
    space_id: &str,
    snap: &PreparedCheckSnapshot,
    rows: &[StoredScopeKnowledge],
    truncated: bool,
    now_ms: i64,
) -> steve_store::Result<DisclosureDecision> {
    if truncated {
        return Ok(DisclosureDecision::Draft {
            reason: "toctou_truncated",
        });
    }
    let Some(space) = space_rows::get_in_workspace(r, ws, space_id)? else {
        return Ok(DisclosureDecision::Draft {
            reason: "space_missing",
        });
    };
    let latest_is_private =
        crate::outbound_v2::gate::is_space_private_audience(r, ws, connection_id, &space, now_ms)?;
    if latest_is_private != snap.is_private {
        return Ok(DisclosureDecision::Draft {
            reason: "toctou_audience_drift",
        });
    }
    let Ok((account, _)) = bindings::connection_account(r, ws, connection_id) else {
        return Ok(DisclosureDecision::Draft {
            reason: "audience_unavailable",
        });
    };
    let Ok(owner) = crate::compose::owner_user(r, ws, connection_id) else {
        return Ok(DisclosureDecision::Draft {
            reason: "audience_unavailable",
        });
    };
    let latest_audience =
        match crate::disclosure::space_audience(r, &space, &account, &owner, now_ms) {
            Ok(a) => a,
            Err(_) => {
                return Ok(DisclosureDecision::Draft {
                    reason: "audience_unavailable",
                });
            }
        };
    if latest_audience != snap.audience {
        return Ok(DisclosureDecision::Draft {
            reason: "toctou_audience_drift",
        });
    }
    let hashes_match = rows.len() == snap.entry_hashes.len()
        && rows
            .iter()
            .zip(snap.entry_hashes.iter())
            .all(|(entry, expected)| entry.entry_hash == *expected);
    if !hashes_match {
        return Ok(DisclosureDecision::Draft {
            reason: "toctou_drift",
        });
    }
    Ok(DisclosureDecision::Allow)
}

#[allow(clippy::too_many_arguments)]
async fn run_disclosure_check(
    ch: &Channels,
    ws: &str,
    scope_hash: &str,
    stage: &'static str,
    budget: Duration,
    candidate_text: &str,
    audience_said: Option<String>,
    prep: steve_store::Result<SnapshotPrep>,
    verify_fn: impl FnOnce(
        &mut steve_store::R<'_>,
        &PreparedCheckSnapshot,
    ) -> steve_store::Result<DisclosureDecision>,
) -> DisclosureDecision {
    let snap = match prep {
        Ok(SnapshotPrep::PrivateSkip) => {
            record_disclosure_verdict(stage, "private_skip");
            return DisclosureDecision::Allow;
        }
        Ok(SnapshotPrep::Stale) => {
            record_disclosure_verdict(stage, "stale_generation");
            return DisclosureDecision::AbortStaleGeneration;
        }
        Ok(SnapshotPrep::Draft(reason)) => {
            record_disclosure_verdict(stage, reason);
            return DisclosureDecision::Draft { reason };
        }
        Ok(SnapshotPrep::Check(snap)) => snap,
        Err(err) => {
            tracing::warn!(
                ws,
                scope_hash,
                stage,
                "disclosure pre-check read failed: {err}"
            );
            record_disclosure_verdict(stage, "store_error");
            return DisclosureDecision::Draft {
                reason: "store_error",
            };
        }
    };

    let verdict = if snap.is_private {
        crate::disclosure::check_private_never(&snap.audience, candidate_text, &snap.knowledge)
    } else {
        let cx = CheckCx {
            ws: ws.to_string(),
            actor: snap.owner.clone(),
            draft_model: None,
            audience_said,
            skip_model: false,
            internal_skip: false,
            audience_seen: None,
            style_samples: Vec::new(),
            patient: false,
        };
        match tokio::time::timeout(
            budget,
            steve_modules::outbound::check(
                ch.modules(),
                &cx,
                &snap.audience,
                candidate_text,
                &snap.knowledge,
            ),
        )
        .await
        {
            Err(_) => {
                record_disclosure_verdict(stage, "timeout");
                return DisclosureDecision::Draft { reason: "timeout" };
            }
            Ok(result) => result.verdict,
        }
    };

    match verdict {
        Verdict::Pass => {}
        Verdict::Leak => {
            record_disclosure_verdict(stage, "leak");
            return DisclosureDecision::Draft { reason: "leak" };
        }
        Verdict::Unchecked => {
            record_disclosure_verdict(stage, "unchecked");
            return DisclosureDecision::Draft {
                reason: "unchecked",
            };
        }
    }

    let verified = ch.store().read(|r| verify_fn(r, &snap));
    match verified {
        Ok(DisclosureDecision::Allow) => {
            record_disclosure_verdict(stage, "pass");
            DisclosureDecision::Allow
        }
        Ok(DisclosureDecision::Draft { reason }) => {
            record_disclosure_verdict(stage, reason);
            DisclosureDecision::Draft { reason }
        }
        Ok(DisclosureDecision::AbortStaleGeneration) => {
            record_disclosure_verdict(stage, "stale_generation");
            DisclosureDecision::AbortStaleGeneration
        }
        Err(err) => {
            tracing::warn!(
                ws,
                scope_hash,
                stage,
                "disclosure post-check read failed: {err}"
            );
            record_disclosure_verdict(stage, "store_error");
            DisclosureDecision::Draft {
                reason: "store_error",
            }
        }
    }
}

/// Runs cumulative disclosure verification for a candidate final reply in `(ws, scope_hash)`.
///
/// 1. Reads scope metadata (`generation`, `knowledge_truncated`), privacy status, audience, and
///    cumulative foreground knowledge in a single consistent `Store::read` snapshot.
/// 2. Drops the read transaction completely before awaiting `steve_modules::outbound::check` with
///    [`SCOPE_DISCLOSURE_CHECK_TIMEOUT`] (15 s).
/// 3. Re-reads scope metadata and cumulative foreground knowledge in a second `Store::read`
///    snapshot to reject any concurrent generation change, truncation toggle, or newly appended
///    entry (`TOCTOU` fail-closed).
#[allow(clippy::too_many_arguments)]
pub async fn check_cumulative_disclosure(
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    space_id: &str,
    scope_hash: &str,
    expected_generation: i64,
    candidate_text: &str,
    audience_said: Option<String>,
    now_ms: i64,
) -> DisclosureDecision {
    check_cumulative_disclosure_with_budget(
        ch,
        ws,
        connection_id,
        space_id,
        scope_hash,
        expected_generation,
        "scope_final",
        SCOPE_DISCLOSURE_CHECK_TIMEOUT,
        candidate_text,
        audience_said,
        now_ms,
    )
    .await
}

/// Variant of [`check_cumulative_disclosure`] allowing `steve_scope_send` to record the metric
/// `stage` and cap non-final mid-turn calls to the turn's remaining disclosure budget.
#[allow(clippy::too_many_arguments)]
pub async fn check_cumulative_disclosure_with_budget(
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    space_id: &str,
    scope_hash: &str,
    expected_generation: i64,
    stage: &'static str,
    budget: Duration,
    candidate_text: &str,
    audience_said: Option<String>,
    now_ms: i64,
) -> DisclosureDecision {
    let prep = ch.store().read(|r| -> steve_store::Result<SnapshotPrep> {
        let Some(scope) = conversation_scopes::get(r, ws, scope_hash)? else {
            return Ok(SnapshotPrep::Stale);
        };
        if scope.effective_state() != ScopeState::Open || scope.generation != expected_generation {
            return Ok(SnapshotPrep::Stale);
        }
        let rows =
            conversation_scopes::list_foreground_knowledge(r, ws, scope_hash, expected_generation)?;
        build_prepared_snapshot(
            r,
            ws,
            connection_id,
            space_id,
            &rows,
            scope.knowledge_truncated,
            now_ms,
        )
    });
    run_disclosure_check(
        ch,
        ws,
        scope_hash,
        stage,
        budget,
        candidate_text,
        audience_said,
        prep,
        |r, snap| {
            let Some(scope) = conversation_scopes::get(r, ws, scope_hash)? else {
                return Ok(DisclosureDecision::AbortStaleGeneration);
            };
            if scope.effective_state() != ScopeState::Open
                || scope.generation != expected_generation
            {
                return Ok(DisclosureDecision::AbortStaleGeneration);
            }
            let rows = conversation_scopes::list_foreground_knowledge(
                r,
                ws,
                scope_hash,
                expected_generation,
            )?;
            verify_audience_and_hashes(
                r,
                ws,
                connection_id,
                space_id,
                snap,
                &rows,
                scope.knowledge_truncated,
                now_ms,
            )
        },
    )
    .await
}

/// Runs fail-closed effective task knowledge disclosure verification before emitting a background
/// `ScopeTaskKind::Item` terminal report.
///
/// Intentionally permits `scope.generation > task.generation` so background items that outlive
/// `/new` or `/clear` are still checked against their originating effective knowledge bundle and
/// reported back to their trigger thread, while drafting fail-closed when the scope is no longer
/// `Open` or when the bundle is truncated (even in private spaces).
#[allow(clippy::too_many_arguments)]
pub async fn check_effective_task_disclosure(
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    space_id: &str,
    scope_hash: &str,
    task_id: &str,
    candidate_text: &str,
    audience_said: Option<String>,
    now_ms: i64,
) -> DisclosureDecision {
    check_effective_task_disclosure_with_budget(
        ch,
        ws,
        connection_id,
        space_id,
        scope_hash,
        task_id,
        "scope_task_terminal",
        SCOPE_DISCLOSURE_CHECK_TIMEOUT,
        candidate_text,
        audience_said,
        now_ms,
    )
    .await
}

/// Variant of [`check_effective_task_disclosure`] allowing callers (such as
/// `ScopeRuntime::scope_send_for_promoted_task`) to supply the metric stage tag and timeout budget.
#[allow(clippy::too_many_arguments)]
pub async fn check_effective_task_disclosure_with_budget(
    ch: &Channels,
    ws: &str,
    connection_id: &str,
    space_id: &str,
    scope_hash: &str,
    task_id: &str,
    stage: &'static str,
    budget: Duration,
    candidate_text: &str,
    audience_said: Option<String>,
    now_ms: i64,
) -> DisclosureDecision {
    let prep = ch.store().read(|r| -> steve_store::Result<SnapshotPrep> {
        let Some(task) = conversation_scopes::get_task(r, ws, task_id)? else {
            return Ok(SnapshotPrep::Stale);
        };
        if task.scope_hash != scope_hash
            || task.status != ScopeTaskStatus::Running
            || task.result_delivered_at.is_some()
        {
            return Ok(SnapshotPrep::Stale);
        }
        let Some(scope) = conversation_scopes::get(r, ws, scope_hash)? else {
            return Ok(SnapshotPrep::Stale);
        };
        if scope.effective_state() != ScopeState::Open {
            return Ok(SnapshotPrep::Draft("scope_not_open"));
        }
        let bundle = conversation_scopes::list_effective_task_knowledge(r, ws, task_id)?;
        build_prepared_snapshot(
            r,
            ws,
            connection_id,
            space_id,
            &bundle.records,
            bundle.truncated,
            now_ms,
        )
    });
    run_disclosure_check(
        ch,
        ws,
        scope_hash,
        stage,
        budget,
        candidate_text,
        audience_said,
        prep,
        |r, snap| {
            let Some(task) = conversation_scopes::get_task(r, ws, task_id)? else {
                return Ok(DisclosureDecision::AbortStaleGeneration);
            };
            if task.scope_hash != scope_hash
                || task.status != ScopeTaskStatus::Running
                || task.result_delivered_at.is_some()
            {
                return Ok(DisclosureDecision::AbortStaleGeneration);
            }
            let Some(scope) = conversation_scopes::get(r, ws, scope_hash)? else {
                return Ok(DisclosureDecision::AbortStaleGeneration);
            };
            if scope.effective_state() != ScopeState::Open {
                return Ok(DisclosureDecision::Draft {
                    reason: "scope_not_open",
                });
            }
            let bundle = conversation_scopes::list_effective_task_knowledge(r, ws, task_id)?;
            verify_audience_and_hashes(
                r,
                ws,
                connection_id,
                space_id,
                snap,
                &bundle.records,
                bundle.truncated,
                now_ms,
            )
        },
    )
    .await
}
