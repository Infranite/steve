//! Fail-closed cumulative foreground disclosure accounting and post-check TOCTOU verification
//! for persistent IM conversation scopes (#1267).
//!
//! Async calls to [`steve_modules::outbound::check`] execute strictly outside any SQLite/Postgres
//! transaction and outside every per-scope mutex, bounded by [`SCOPE_DISCLOSURE_CHECK_TIMEOUT`].

use steve_modules::outbound::{Audience, CheckCx, KnowledgeUse, Verdict};
use steve_store::Store;
use steve_store::StoreError;
use steve_store::channel_spaces::rows as space_rows;
use steve_store::conversation_scopes::{self, RecordKnowledgeOutcome, ScopeState};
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
    let prep = ch.store().read(|r| -> steve_store::Result<SnapshotPrep> {
        let Some(scope) = conversation_scopes::get(r, ws, scope_hash)? else {
            return Ok(SnapshotPrep::Stale);
        };
        if scope.effective_state() != ScopeState::Open || scope.generation != expected_generation {
            return Ok(SnapshotPrep::Stale);
        }
        let Some(space) = space_rows::get_in_workspace(r, ws, space_id)? else {
            return Ok(SnapshotPrep::Draft("space_missing"));
        };
        let is_private = crate::outbound_v2::gate::is_space_private_audience(
            r,
            ws,
            connection_id,
            &space,
            now_ms,
        )?;
        let rows =
            conversation_scopes::list_foreground_knowledge(r, ws, scope_hash, expected_generation)?;
        if is_private && rows.is_empty() {
            return Ok(SnapshotPrep::PrivateSkip);
        }
        if !is_private && scope.knowledge_truncated {
            return Ok(SnapshotPrep::Draft("knowledge_truncated"));
        }
        let Ok((account, _)) = bindings::connection_account(r, ws, connection_id) else {
            return Ok(SnapshotPrep::Draft("audience_unavailable"));
        };
        let Ok(owner) = crate::compose::owner_user(r, ws, connection_id) else {
            return Ok(SnapshotPrep::Draft("audience_unavailable"));
        };
        let audience = match crate::disclosure::space_audience(r, &space, &account, &owner, now_ms)
        {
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
    });

    let snap = match prep {
        Ok(SnapshotPrep::PrivateSkip) => {
            record_disclosure_verdict("scope_final", "private_skip");
            return DisclosureDecision::Allow;
        }
        Ok(SnapshotPrep::Stale) => {
            record_disclosure_verdict("scope_final", "stale_generation");
            return DisclosureDecision::AbortStaleGeneration;
        }
        Ok(SnapshotPrep::Draft(reason)) => {
            record_disclosure_verdict("scope_final", reason);
            return DisclosureDecision::Draft { reason };
        }
        Ok(SnapshotPrep::Check(snap)) => snap,
        Err(err) => {
            tracing::warn!(ws, scope_hash, "disclosure pre-check read failed: {err}");
            record_disclosure_verdict("scope_final", "store_error");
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
            actor: snap.owner,
            draft_model: None,
            audience_said,
            skip_model: false,
            internal_skip: false,
            audience_seen: None,
            style_samples: Vec::new(),
            patient: false,
        };
        match tokio::time::timeout(
            SCOPE_DISCLOSURE_CHECK_TIMEOUT,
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
                record_disclosure_verdict("scope_final", "timeout");
                return DisclosureDecision::Draft { reason: "timeout" };
            }
            Ok(result) => result.verdict,
        }
    };

    match verdict {
        Verdict::Pass => {}
        Verdict::Leak => {
            record_disclosure_verdict("scope_final", "leak");
            return DisclosureDecision::Draft { reason: "leak" };
        }
        Verdict::Unchecked => {
            record_disclosure_verdict("scope_final", "unchecked");
            return DisclosureDecision::Draft {
                reason: "unchecked",
            };
        }
    }

    // Post-check TOCTOU re-verification in a single read snapshot.
    let verified = ch
        .store()
        .read(|r| -> steve_store::Result<DisclosureDecision> {
            let Some(scope) = conversation_scopes::get(r, ws, scope_hash)? else {
                return Ok(DisclosureDecision::AbortStaleGeneration);
            };
            if scope.effective_state() != ScopeState::Open
                || scope.generation != expected_generation
            {
                return Ok(DisclosureDecision::AbortStaleGeneration);
            }
            if !snap.is_private && scope.knowledge_truncated {
                return Ok(DisclosureDecision::Draft {
                    reason: "toctou_truncated",
                });
            }
            let Some(space) = space_rows::get_in_workspace(r, ws, space_id)? else {
                return Ok(DisclosureDecision::Draft {
                    reason: "space_missing",
                });
            };
            let latest_is_private = crate::outbound_v2::gate::is_space_private_audience(
                r,
                ws,
                connection_id,
                &space,
                now_ms,
            )?;
            if snap.is_private && !latest_is_private {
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
            let rows = conversation_scopes::list_foreground_knowledge(
                r,
                ws,
                scope_hash,
                expected_generation,
            )?;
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
        });

    match verified {
        Ok(DisclosureDecision::Allow) => {
            record_disclosure_verdict("scope_final", "pass");
            DisclosureDecision::Allow
        }
        Ok(DisclosureDecision::Draft { reason }) => {
            record_disclosure_verdict("scope_final", reason);
            DisclosureDecision::Draft { reason }
        }
        Ok(DisclosureDecision::AbortStaleGeneration) => {
            record_disclosure_verdict("scope_final", "stale_generation");
            DisclosureDecision::AbortStaleGeneration
        }
        Err(err) => {
            tracing::warn!(ws, scope_hash, "disclosure post-check read failed: {err}");
            record_disclosure_verdict("scope_final", "store_error");
            DisclosureDecision::Draft {
                reason: "store_error",
            }
        }
    }
}
