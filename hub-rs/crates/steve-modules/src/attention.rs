//! Shared transactional intake gate, upstream sync, write-back guard, settings projection,
//! and low act-rate review decision handler for plugin/source owner to-dos (`#1207`).
//!
//! `steve-core::intake::Core::submit_attention_candidate` calls into this module so `OwnerTodo`,
//! `ItemCandidate` (`#1191`), and `Fyi` all traverse one unified intake policy gate without
//! creating a reverse dependency from domain modules (`steve-digest`, `steve-github`) onto
//! `steve-core`.

use std::collections::BTreeMap;

use serde_json::json;
use steve_store::attention_intake::{self, NewCandidateLog, NewTypeReview, TypeSettingRow};
use steve_store::auto_outputs::{self, NewAutoOutput};
use steve_store::digest::{Todo, TodoFields, TodoInput, TodoSyncMeta, Todos};
use steve_store::{Decision, DecisionRows, Members, NewDecision, Read, W};
use steve_types::{
    ATTENTION_TYPE_REVIEW_CHOICE_DISABLE, ATTENTION_TYPE_REVIEW_CHOICE_KEEP,
    ATTENTION_TYPE_REVIEW_SUBJECT_TYPE, AUTO_OUTPUT_MIN_ACT_RATE_PCT,
    AUTO_OUTPUT_REVIEW_MIN_SAMPLES, AUTO_OUTPUT_REVIEW_WINDOW_DAYS, AUTO_OUTPUT_REVIEW_WINDOW_MS,
    AskKind, AttentionCandidate, AttentionCandidateTypeSetting, AttentionRecordReason,
    AttentionSourceSettingView, AttentionSpec, AttentionSubmitOutcome, AttentionTypeReviewPrompt,
    AudienceKind, AutoOutputSeverity, CandidateKind, ChannelsEvent, DecisionPrompt, DomainEvent,
    INFERRED_TODO_PER_SOURCE_PER_HOUR, INFERRED_TODO_RATE_WINDOW_MS, ProducerKind, SourceRef,
    TodoDue, TodoOrigin, UpstreamState,
};

use crate::decisions::{DecisionCx, DecisionHandler, DecisionOutcome, choice_result};
use crate::item_sources::SourceIntakeState;
use crate::outbound::{strip_decision_prompt_fences, strip_untrusted_fences};
use crate::{ApiError, ApiResult, Registry};

fn fallback_source_label(source_id: &str) -> String {
    match source_id {
        "github" => "GitHub".to_owned(),
        "digest" => "Digest".to_owned(),
        "mail" => "Mail".to_owned(),
        "channel" => "Channel".to_owned(),
        "flow" => "Flow".to_owned(),
        other => other.to_owned(),
    }
}

/// Resolves `(source_id, source_label, spec_opt)` purely from registered providers' declared
/// [`AttentionSpec`] entries, checking first the owning provider for `source`, then any provider
/// whose declared `candidate_types` contains `candidate_type` (for example, `digest` declaring
/// `asked_me` across channel spaces and mail threads while still honoring each space/folder's own
/// `intake_mode`), and finally falling back to `SourceRef::source_kind()`.
pub fn resolve_source_meta(
    registry: &Registry,
    source: &SourceRef,
    candidate_type: &str,
) -> (String, String, Option<AttentionSpec>) {
    let owning = registry.item_source_for(source);
    if let Some(provider) = owning
        && let Some(spec) = provider.attention_spec()
        && spec
            .candidate_types
            .iter()
            .any(|ct| ct.id == candidate_type)
    {
        return (
            spec.source_id.clone(),
            spec.source_label.clone(),
            Some(spec),
        );
    }
    if !candidate_type.is_empty()
        && let Some(spec) = registry.attention_specs().into_iter().find(|spec| {
            spec.candidate_types
                .iter()
                .any(|ct| ct.id == candidate_type)
        })
    {
        return (
            spec.source_id.clone(),
            spec.source_label.clone(),
            Some(spec),
        );
    }
    if let Some(provider) = owning {
        if let Some(spec) = provider.attention_spec() {
            return (
                spec.source_id.clone(),
                spec.source_label.clone(),
                Some(spec),
            );
        }
        let id = provider.id().to_owned();
        let label = fallback_source_label(&id);
        return (id, label, None);
    }
    let kind = source.source_kind().to_owned();
    let label = fallback_source_label(&kind);
    (kind, label, None)
}

/// Resolves the provider's [`SourceIntakeState`] inside `w`. Defaults to `Propose` when no
/// provider claims `source`.
pub fn resolve_intake_state(
    w: &mut W<'_>,
    registry: &Registry,
    ws: &str,
    source: &SourceRef,
) -> ApiResult<SourceIntakeState> {
    match registry.item_source_for(source) {
        Some(provider) => provider.intake_mode(w, ws, source),
        None => Ok(SourceIntakeState::Propose),
    }
}

fn emit_candidate_metric(
    connection: &str,
    candidate_type: &str,
    kind: CandidateKind,
    outcome: &str,
) {
    metrics::counter!(
        "steve_attention_candidates_total",
        "connection" => connection.to_owned(),
        "type" => candidate_type.to_owned(),
        "kind" => kind.as_str(),
        "outcome" => outcome.to_owned(),
    )
    .increment(1);
}

fn emit_digest_event(w: &mut W<'_>, ws: &str, id: &str) {
    w.emit(DomainEvent::from(ChannelsEvent::Digest {
        id: id.to_owned(),
        ws: ws.into(),
    }));
}

fn clean_opt_text(value: Option<&str>) -> Option<String> {
    value
        .map(strip_untrusted_fences)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Validates and normalizes an incoming candidate navigation link at the intake boundary.
/// Allows only in-app `#/` routes and `http://` / `https://` URLs with a non-empty authority
/// and no ASCII control characters or whitespace; rejects/strips everything else (`javascript:`,
/// `data:`, `file:`, relative paths).
pub fn sanitize_candidate_link(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty()
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return None;
    }
    if trimmed.starts_with("#/") {
        return Some(trimmed.to_owned());
    }
    let bytes = trimmed.as_bytes();
    let (scheme, lower_prefix_len) = if bytes
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"https://"))
    {
        ("https://", 8)
    } else if bytes
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"http://"))
    {
        ("http://", 7)
    } else {
        return None;
    };
    let rest = &trimmed[lower_prefix_len..];
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return None;
    }
    Some(format!("{scheme}{rest}"))
}

/// Persists a `recorded` entry in `attention_candidates_log` and increments
/// `steve_attention_candidates_total{outcome="recorded"}`. Shared by `steve-core::intake` for
/// `ItemCandidate` / `Fyi` / `RecordOnly` gating.
pub fn record_candidate_in_tx(
    w: &mut W<'_>,
    registry: &Registry,
    ws: &str,
    candidate: &AttentionCandidate,
    reason: AttentionRecordReason,
    now: i64,
) -> ApiResult<AttentionSubmitOutcome> {
    let (source_id, source_label, _) =
        resolve_source_meta(registry, &candidate.source, candidate.candidate_type.trim());
    let conn = candidate.source.connection_key();
    let scope_key = candidate.source.scope_key();
    let title = strip_untrusted_fences(candidate.title.trim());
    let clean_link = sanitize_candidate_link(candidate.link.as_deref());
    attention_intake::record_candidate(
        w,
        &NewCandidateLog {
            ws,
            owner: candidate.owner_user_id.trim(),
            source_id: &source_id,
            source_connection: conn,
            source_kind: candidate.source.source_kind(),
            source_label: &source_label,
            scope_key: &scope_key,
            candidate_type: candidate.candidate_type.trim(),
            kind: candidate.kind.as_str(),
            dedupe_key: candidate.dedupe_key.trim(),
            title: &title,
            link: clean_link.as_deref(),
            outcome: "recorded",
            reason: Some(reason.as_str()),
            todo_id: None,
            now,
        },
    )?;
    emit_candidate_metric(
        conn,
        candidate.candidate_type.trim(),
        candidate.kind,
        "recorded",
    );
    Ok(AttentionSubmitOutcome::Recorded { reason })
}

/// Validates and routes an [`AttentionCandidate`] of kind `OwnerTodo` (or `Fyi` / `RecordOnly`)
/// inside the caller's write transaction `w`.
///
/// Enforces:
/// 1. `SourceIntakeState::RecordOnly` records without creating or mutating rows.
/// 2. `CandidateKind::Fyi` records without creating a to-do.
/// 3. `owner_user_id` must be a deterministic, active member of `ws`.
/// 4. Dedupe on `(workspace_id, owner, source_connection, dedupe_key)`.
/// 5. Upstream `Done` / `Cancelled` closes open non-detached to-dos with writer `source:<conn>`;
///    owner-reopened (`sync_detached = true`) to-dos ignore upstream completion.
/// 6. Per-type owner setting (`attention_type_settings` falling back to `CandidateType::default_enabled`).
/// 7. `"Not mine"` tombstone on `(workspace_id, owner, source.scope_key(), candidate_type)`.
/// 8. Rolling hourly rate limit (`INFERRED_TODO_PER_SOURCE_PER_HOUR`), folding excess into
///    `outcome = "capped"` rows surfaced as `"Steve noted n from <source>"`.
/// 9. Inserts `TodoOrigin::Inferred { source }` + `attention_candidates_log` + `auto_outputs`.
pub fn submit_owner_todo_in_tx(
    w: &mut W<'_>,
    registry: &Registry,
    ws: &str,
    candidate: &AttentionCandidate,
    now: i64,
) -> ApiResult<AttentionSubmitOutcome> {
    let conn = candidate.source.connection_key().trim();
    let dedupe_key = candidate.dedupe_key.trim();
    let candidate_type = candidate.candidate_type.trim();
    let owner = candidate.owner_user_id.trim();

    let mut invalid = Vec::new();
    if conn.is_empty() {
        invalid.push("source.connection".to_owned());
    }
    if dedupe_key.is_empty() {
        invalid.push("dedupe_key".to_owned());
    }
    if candidate_type.is_empty() {
        invalid.push("candidate_type".to_owned());
    }
    if owner.is_empty() {
        invalid.push("owner_user_id".to_owned());
    }
    if !invalid.is_empty() {
        return Err(ApiError::Invalid(invalid));
    }

    if Members::new(w).role(ws, owner)?.is_none() {
        return Err(ApiError::Forbidden(
            "candidate owner is not a member of this workspace".to_owned(),
        ));
    }

    if resolve_intake_state(w, registry, ws, &candidate.source)? == SourceIntakeState::RecordOnly {
        return record_candidate_in_tx(
            w,
            registry,
            ws,
            candidate,
            AttentionRecordReason::RecordOnlySource,
            now,
        );
    }

    if candidate.kind == CandidateKind::Fyi {
        return record_candidate_in_tx(w, registry, ws, candidate, AttentionRecordReason::Fyi, now);
    }

    if candidate.kind != CandidateKind::OwnerTodo {
        return Err(ApiError::Rule(
            "non-owner-todo candidate must be routed through Core::submit_attention_candidate"
                .to_owned(),
        ));
    }

    let (source_id, source_label, spec_opt) =
        resolve_source_meta(registry, &candidate.source, candidate_type);
    let source_kind = candidate.source.source_kind();
    let scope_key = candidate.source.scope_key();
    let clean_title = strip_untrusted_fences(candidate.title.trim())
        .trim()
        .to_owned();
    let clean_link = sanitize_candidate_link(candidate.link.as_deref());
    let clean_link_label = clean_opt_text(candidate.link_label.as_deref());
    let clean_closed_label = clean_opt_text(candidate.closed_label.as_deref());
    let clean_requester = clean_opt_text(candidate.requester.as_deref());
    let (due, due_date) = match &candidate.due {
        Some(TodoDue::At(ms)) => (Some(*ms), None),
        Some(TodoDue::Date(day)) => (None, Some(day.trim().to_owned())),
        None => (None, None),
    };

    if let Some(existing) = Todos(w).find_by_source_dedupe(ws, owner, conn, dedupe_key)? {
        match candidate.upstream {
            UpstreamState::Open => {
                if existing.state == "open" && !existing.sync_detached {
                    let owner_edited = !existing.writer.starts_with("source:");
                    let next_text = (!owner_edited
                        && !clean_title.is_empty()
                        && clean_title != existing.fields.text)
                        .then_some(clean_title.as_str());
                    let next_due = (!owner_edited && due.is_some() && due != existing.fields.due)
                        .then_some(due)
                        .flatten();
                    let next_due_date = (!owner_edited
                        && due.is_none()
                        && due_date.is_some()
                        && due_date.as_deref() != existing.fields.due_date.as_deref())
                    .then_some(due_date.as_deref())
                    .flatten();
                    let next_link = clean_link
                        .as_deref()
                        .filter(|v| Some(*v) != existing.source_link.as_deref());
                    let next_link_label = clean_link_label
                        .as_deref()
                        .filter(|v| Some(*v) != existing.source_link_label.as_deref());
                    let next_requester = clean_requester
                        .as_deref()
                        .filter(|v| Some(*v) != existing.requester.as_deref());
                    let upstream_changed = existing.upstream_state != Some(UpstreamState::Open);
                    if upstream_changed
                        || next_text.is_some()
                        || next_due.is_some()
                        || next_due_date.is_some()
                        || next_link.is_some()
                        || next_link_label.is_some()
                        || next_requester.is_some()
                    {
                        Todos(w).update_from_upstream_open(
                            ws,
                            &existing.id,
                            next_text,
                            next_due,
                            next_due_date,
                            next_link,
                            next_link_label,
                            next_requester,
                            now,
                        )?;
                    }
                } else if !existing.sync_detached
                    && existing.upstream_state != Some(UpstreamState::Open)
                {
                    Todos(w).set_upstream_state(
                        ws,
                        &existing.id,
                        UpstreamState::Open,
                        None,
                        now,
                    )?;
                }
                emit_candidate_metric(conn, candidate_type, candidate.kind, "deduped");
                return Ok(AttentionSubmitOutcome::Deduped {
                    todo_id: Some(existing.id),
                });
            }
            UpstreamState::Done | UpstreamState::Cancelled => {
                let state_label = candidate.upstream.as_str();
                let closed_tag = clean_closed_label
                    .as_deref()
                    .unwrap_or(source_label.as_str());
                if existing.sync_detached {
                    if existing.upstream_state != Some(candidate.upstream) {
                        Todos(w).set_upstream_state(
                            ws,
                            &existing.id,
                            candidate.upstream,
                            None,
                            now,
                        )?;
                    }
                    metrics::counter!(
                        "steve_attention_upstream_sync_total",
                        "state" => "detached"
                    )
                    .increment(1);
                    emit_candidate_metric(conn, candidate_type, candidate.kind, "deduped");
                    return Ok(AttentionSubmitOutcome::Detached {
                        todo_id: existing.id,
                    });
                }
                if existing.state == "open" {
                    let target_state = if candidate.upstream == UpstreamState::Done {
                        "done"
                    } else {
                        "dropped"
                    };
                    let writer = format!("source:{conn}");
                    if Todos(w).close_from_upstream(
                        ws,
                        &existing.id,
                        target_state,
                        &writer,
                        candidate.upstream,
                        Some(closed_tag),
                        now,
                    )? {
                        emit_digest_event(w, ws, &existing.id);
                        metrics::counter!(
                            "steve_attention_upstream_sync_total",
                            "state" => state_label
                        )
                        .increment(1);
                        metrics::counter!(
                            "steve_todo_closed_total",
                            "by" => "source",
                            "state" => target_state
                        )
                        .increment(1);
                        emit_candidate_metric(conn, candidate_type, candidate.kind, "deduped");
                        return Ok(AttentionSubmitOutcome::Closed {
                            todo_id: existing.id,
                            state: target_state.to_owned(),
                        });
                    }
                } else if existing.upstream_state != Some(candidate.upstream) {
                    Todos(w).set_upstream_state(ws, &existing.id, candidate.upstream, None, now)?;
                }
                emit_candidate_metric(conn, candidate_type, candidate.kind, "deduped");
                return Ok(AttentionSubmitOutcome::Deduped {
                    todo_id: Some(existing.id),
                });
            }
        }
    }

    if candidate.upstream != UpstreamState::Open {
        let dismissed =
            attention_intake::dismiss_capped_for_dedupe(w, ws, owner, conn, dedupe_key, now)?;
        if dismissed > 0 {
            emit_digest_event(w, ws, conn);
            return record_candidate_in_tx(
                w,
                registry,
                ws,
                candidate,
                AttentionRecordReason::UpstreamAlreadyClosed,
                now,
            );
        }
        emit_candidate_metric(conn, candidate_type, candidate.kind, "recorded");
        return Ok(AttentionSubmitOutcome::Recorded {
            reason: AttentionRecordReason::UpstreamAlreadyClosed,
        });
    }

    if clean_title.is_empty() {
        return Err(ApiError::Invalid(vec!["title".to_owned()]));
    }

    let default_enabled = spec_opt
        .as_ref()
        .and_then(|spec| spec.candidate_types.iter().find(|t| t.id == candidate_type))
        .is_none_or(|t| t.default_enabled);
    let enabled = attention_intake::get_type_setting(w, ws, owner, &source_id, candidate_type)?
        .map_or(default_enabled, |row| row.enabled);
    if !enabled {
        return record_candidate_in_tx(
            w,
            registry,
            ws,
            candidate,
            AttentionRecordReason::TypeDisabled,
            now,
        );
    }

    if attention_intake::is_tombstoned(w, ws, owner, &scope_key, candidate_type)? {
        return record_candidate_in_tx(
            w,
            registry,
            ws,
            candidate,
            AttentionRecordReason::Tombstoned,
            now,
        );
    }

    let rate_since = now.saturating_sub(INFERRED_TODO_RATE_WINDOW_MS);
    let recent =
        attention_intake::count_recent_created_for_connection(w, ws, owner, conn, rate_since)?;
    if recent >= INFERRED_TODO_PER_SOURCE_PER_HOUR {
        let inserted_new = attention_intake::upsert_active_capped(
            w,
            &NewCandidateLog {
                ws,
                owner,
                source_id: &source_id,
                source_connection: conn,
                source_kind,
                source_label: &source_label,
                scope_key: &scope_key,
                candidate_type,
                kind: candidate.kind.as_str(),
                dedupe_key,
                title: &clean_title,
                link: clean_link.as_deref(),
                outcome: "capped",
                reason: None,
                todo_id: None,
                now,
            },
        )?;
        let count = attention_intake::count_active_noted_for_connection(w, ws, owner, conn)?;
        emit_candidate_metric(conn, candidate_type, candidate.kind, "capped");
        if inserted_new {
            emit_digest_event(w, ws, conn);
        }
        return Ok(AttentionSubmitOutcome::Capped {
            source_key: conn.to_owned(),
            count,
        });
    }

    let fields = TodoFields {
        text: clean_title.clone(),
        kind: "todo".to_owned(),
        assignee: "owner".to_owned(),
        due,
        due_date,
        ..Default::default()
    };
    let origin = TodoOrigin::inferred(candidate.source.clone());
    let writer = format!("source:{conn}");
    let Some(todo_id) = Todos(w).insert_if_not_deduped(TodoInput {
        ws,
        owner,
        fields: &fields,
        origin,
        writer: &writer,
        packet: None,
        inferred_kind: candidate.inferred_kind,
        sync: TodoSyncMeta {
            connection: Some(conn),
            dedupe_key: Some(dedupe_key),
            candidate_type: Some(candidate_type),
            link: clean_link.as_deref(),
            link_label: clean_link_label.as_deref(),
            closed_label: None,
            upstream_state: Some(UpstreamState::Open),
            requester: clean_requester.as_deref(),
        },
        now,
    })?
    else {
        let existing_id = Todos(w)
            .find_by_source_dedupe(ws, owner, conn, dedupe_key)?
            .map(|row| row.id);
        emit_candidate_metric(conn, candidate_type, candidate.kind, "deduped");
        return Ok(AttentionSubmitOutcome::Deduped {
            todo_id: existing_id,
        });
    };

    let _ = attention_intake::dismiss_capped_for_dedupe(w, ws, owner, conn, dedupe_key, now)?;

    attention_intake::record_candidate(
        w,
        &NewCandidateLog {
            ws,
            owner,
            source_id: &source_id,
            source_connection: conn,
            source_kind,
            source_label: &source_label,
            scope_key: &scope_key,
            candidate_type,
            kind: candidate.kind.as_str(),
            dedupe_key,
            title: &clean_title,
            link: clean_link.as_deref(),
            outcome: "created",
            reason: None,
            todo_id: Some(&todo_id),
            now,
        },
    )?;

    let producer_kind = if source_id == "digest" {
        ProducerKind::Digest
    } else {
        ProducerKind::Module
    };
    let producer_id = format!("{source_id}:{candidate_type}");
    let auto_dedupe = format!("attn:{owner}:{conn}:{dedupe_key}");
    auto_outputs::insert(
        w,
        &NewAutoOutput {
            ws,
            producer_kind,
            producer_id: &producer_id,
            audience_kind: AudienceKind::Owner,
            audience_ref: Some(owner),
            ask_kind: AskKind::Do,
            due,
            severity: AutoOutputSeverity::Normal,
            headline: &clean_title,
            source_conv: None,
            source_message_id: None,
            source_label: Some(&source_label),
            source_href: clean_link.as_deref(),
            target_kind: Some("todo"),
            target_id: Some(&todo_id),
            parent_item_id: None,
            child_item_id: None,
            dedupe_key: Some(&auto_dedupe),
            now,
        },
    )
    .map_err(|err| ApiError::Internal(err.to_string()))?;

    emit_candidate_metric(conn, candidate_type, candidate.kind, "created");
    metrics::counter!(
        "steve_todo_created_total",
        "origin" => "inferred",
        "assignee" => "owner",
        "source_kind" => source_kind,
    )
    .increment(1);
    emit_digest_event(w, ws, &todo_id);

    Ok(AttentionSubmitOutcome::Created { todo_id })
}

/// Captured parameters for dispatching an opt-in upstream completion write-back **after** the
/// local database write transaction commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingUpstreamWriteBack {
    pub ws: String,
    pub todo_id: String,
    pub source_ref: SourceRef,
    pub dedupe_key: String,
    pub candidate_type: String,
}

/// Pure read-only gate run inside the transaction: returns `Some(PendingUpstreamWriteBack)` ONLY
/// if the provider declares `supports_complete_upstream = true` AND the owner enabled
/// `complete_upstream` for that `(source_id, candidate_type)`.
pub fn pending_upstream_write_back(
    r: &mut impl Read,
    registry: &Registry,
    ws: &str,
    todo: &Todo,
) -> ApiResult<Option<PendingUpstreamWriteBack>> {
    let Some(source_ref) = todo.origin.source_ref() else {
        return Ok(None);
    };
    let (Some(dedupe_key), Some(candidate_type)) = (
        todo.source_dedupe_key.as_deref(),
        todo.candidate_type.as_deref(),
    ) else {
        return Ok(None);
    };
    let Some(provider) = registry.item_source_for(source_ref) else {
        return Ok(None);
    };
    let Some(spec) = provider.attention_spec() else {
        return Ok(None);
    };
    if !spec.supports_complete_upstream {
        return Ok(None);
    }
    let opted_in =
        attention_intake::get_type_setting(r, ws, &todo.owner, &spec.source_id, candidate_type)?
            .is_some_and(|row| row.complete_upstream);
    if !opted_in {
        return Ok(None);
    }
    Ok(Some(PendingUpstreamWriteBack {
        ws: ws.to_owned(),
        todo_id: todo.id.clone(),
        source_ref: source_ref.clone(),
        dedupe_key: dedupe_key.to_owned(),
        candidate_type: candidate_type.to_owned(),
    }))
}

/// Dispatches `provider.complete_upstream(...)` **outside** any database write lock after local
/// completion has committed. Errors are logged via `tracing::warn!` and never roll back the
/// owner's local `done` state.
pub fn dispatch_upstream_write_back(
    registry: &Registry,
    pending: &PendingUpstreamWriteBack,
) -> bool {
    let Some(provider) = registry.item_source_for(&pending.source_ref) else {
        return false;
    };
    match provider.complete_upstream(
        &pending.ws,
        &pending.source_ref,
        &pending.dedupe_key,
        &pending.candidate_type,
    ) {
        Ok(dispatched) => dispatched,
        Err(err) => {
            tracing::warn!(
                workspace = %pending.ws,
                todo_id = %pending.todo_id,
                candidate_type = %pending.candidate_type,
                dedupe_key = %pending.dedupe_key,
                error = %err,
                "upstream todo completion write-back failed after local done commit"
            );
            false
        }
    }
}

/// Builds the owner's Settings view purely from registered [`AttentionSpec`] declarations.
pub fn list_source_settings(
    r: &mut impl Read,
    registry: &Registry,
    ws: &str,
    owner: &str,
    now: i64,
) -> ApiResult<Vec<AttentionSourceSettingView>> {
    let stored: BTreeMap<(String, String), TypeSettingRow> =
        attention_intake::list_type_settings(r, ws, owner)?
            .into_iter()
            .map(|row| ((row.source_id.clone(), row.candidate_type.clone()), row))
            .collect();
    let since = now.saturating_sub(AUTO_OUTPUT_REVIEW_WINDOW_MS);
    let stats = attention_intake::act_rate_stats_since(r, ws, owner, since)?;

    let out = registry
        .attention_specs()
        .into_iter()
        .map(|spec| {
            let candidate_types = spec
                .candidate_types
                .into_iter()
                .map(|ct| {
                    let key = (spec.source_id.clone(), ct.id.clone());
                    let saved = stored.get(&key);
                    let enabled = saved.map_or(ct.default_enabled, |s| s.enabled);
                    let complete_upstream = spec.supports_complete_upstream
                        && saved.is_some_and(|s| s.complete_upstream);
                    let rate = stats.get(&key).copied().unwrap_or_default();
                    let act_rate_pct = (rate.total > 0).then(|| (rate.acted * 100) / rate.total);
                    AttentionCandidateTypeSetting {
                        id: ct.id,
                        label: ct.label,
                        description: ct.description,
                        enabled,
                        complete_upstream,
                        acted_count: rate.acted,
                        total_count: rate.total,
                        act_rate_pct,
                    }
                })
                .collect();
            AttentionSourceSettingView {
                source_id: spec.source_id,
                source_label: spec.source_label,
                supports_state_sync: spec.supports_state_sync,
                supports_complete_upstream: spec.supports_complete_upstream,
                candidate_types,
            }
        })
        .collect();
    Ok(out)
}

/// Evaluates 14-day act rates for every enabled declared candidate type of `owner` and opens at
/// most one `attention_type_review` decision card when `total >= AUTO_OUTPUT_REVIEW_MIN_SAMPLES`
/// and `acted / total < AUTO_OUTPUT_MIN_ACT_RATE` (`10%`).
pub fn evaluate_attention_act_rates(
    w: &mut W<'_>,
    registry: &Registry,
    ws: &str,
    owner: &str,
    now: i64,
) -> ApiResult<Vec<String>> {
    if !steve_store::approval::owner(w, ws, owner)? {
        return Ok(Vec::new());
    }
    let window_start = now.saturating_sub(AUTO_OUTPUT_REVIEW_WINDOW_MS);
    let stats = attention_intake::act_rate_stats_since(w, ws, owner, window_start)?;
    let stored: BTreeMap<(String, String), TypeSettingRow> =
        attention_intake::list_type_settings(w, ws, owner)?
            .into_iter()
            .map(|row| ((row.source_id.clone(), row.candidate_type.clone()), row))
            .collect();

    let mut opened = Vec::new();
    for spec in registry.attention_specs() {
        for ct in spec.candidate_types {
            let key = (spec.source_id.clone(), ct.id.clone());
            let enabled = stored.get(&key).map_or(ct.default_enabled, |s| s.enabled);
            if !enabled {
                continue;
            }
            let rate = stats.get(&key).copied().unwrap_or_default();
            if rate.total < AUTO_OUTPUT_REVIEW_MIN_SAMPLES {
                continue;
            }
            if rate.acted.saturating_mul(100)
                >= rate.total.saturating_mul(AUTO_OUTPUT_MIN_ACT_RATE_PCT)
            {
                continue;
            }
            if attention_intake::has_recent_or_open_review(
                w,
                ws,
                owner,
                &spec.source_id,
                &ct.id,
                window_start,
            )? {
                continue;
            }
            let review_id = steve_store::uid("atr");
            let mut prompt =
                DecisionPrompt::AttentionTypeReview(Box::new(AttentionTypeReviewPrompt {
                    source_id: spec.source_id.clone(),
                    source_label: spec.source_label.clone(),
                    candidate_type: ct.id.clone(),
                    candidate_type_label: ct.label.clone(),
                    acted_count: rate.acted,
                    total_count: rate.total,
                    window_days: AUTO_OUTPUT_REVIEW_WINDOW_DAYS,
                    min_act_rate_pct: AUTO_OUTPUT_MIN_ACT_RATE_PCT,
                }));
            strip_decision_prompt_fences(&mut prompt);
            let dec = DecisionRows(w).open(&NewDecision {
                workspace_id: ws.to_owned(),
                kind: "propose".to_owned(),
                subject_type: ATTENTION_TYPE_REVIEW_SUBJECT_TYPE.to_owned(),
                subject_id: review_id.clone(),
                question: String::new(),
                question_template: Some(prompt),
                options: Some(vec![
                    ATTENTION_TYPE_REVIEW_CHOICE_DISABLE.to_owned(),
                    ATTENTION_TYPE_REVIEW_CHOICE_KEEP.to_owned(),
                ]),
                requested_by: "steve".to_owned(),
                card: None,
                ..Default::default()
            })?;
            attention_intake::insert_type_review(
                w,
                &NewTypeReview {
                    id: &review_id,
                    ws,
                    owner,
                    source_id: &spec.source_id,
                    candidate_type: &ct.id,
                    decision_id: Some(&dec.id),
                    acted_count: rate.acted,
                    total_count: rate.total,
                    window_start,
                    now,
                },
            )?;
            opened.push(dec.id);
        }
    }
    Ok(opened)
}

/// Decision handler for `subject_type = "attention_type_review"` cards opened when a candidate
/// type's 14-day act rate falls below `AUTO_OUTPUT_MIN_ACT_RATE` (`10%`).
pub struct AttentionTypeReviewDecisions;

impl DecisionHandler for AttentionTypeReviewDecisions {
    fn resolve(&self, tx: &mut W<'_>, cx: &DecisionCx, d: &Decision) -> ApiResult<DecisionOutcome> {
        if !steve_store::approval::owner(tx, cx.ws, cx.actor)? {
            return Err(ApiError::Forbidden(
                "only the workspace owner can answer an attention type review card".to_owned(),
            ));
        }
        let review = match attention_intake::get_type_review(tx, cx.ws, &d.subject_id)? {
            Some(row) => Some(row),
            None => attention_intake::get_type_review_by_decision(tx, cx.ws, &d.id)?,
        };
        let Some(review) = review else {
            return Ok(DecisionOutcome::Expired(
                json!({ "reason": "review_missing" }),
            ));
        };
        if review.owner != cx.actor {
            return Err(ApiError::Forbidden(
                "only the attention review owner can answer this card".to_owned(),
            ));
        }
        let now = chrono::Utc::now().timestamp_millis();
        match cx.choice {
            ATTENTION_TYPE_REVIEW_CHOICE_DISABLE | "yes" => {
                let complete_upstream = attention_intake::get_type_setting(
                    tx,
                    cx.ws,
                    &review.owner,
                    &review.source_id,
                    &review.candidate_type,
                )?
                .is_some_and(|row| row.complete_upstream);
                attention_intake::upsert_type_setting(
                    tx,
                    cx.ws,
                    &review.owner,
                    &review.source_id,
                    &review.candidate_type,
                    false,
                    complete_upstream,
                    now,
                )?;
                attention_intake::set_type_review_state(tx, cx.ws, &review.id, "disabled", now)?;
                Ok(DecisionOutcome::Resolved(choice_result(cx)))
            }
            ATTENTION_TYPE_REVIEW_CHOICE_KEEP | "no" | "dismiss" => {
                attention_intake::set_type_review_state(tx, cx.ws, &review.id, "kept", now)?;
                Ok(DecisionOutcome::Resolved(choice_result(cx)))
            }
            _ => Err(ApiError::Invalid(vec!["choice".to_owned()])),
        }
    }

    fn before_undo(&self, tx: &mut W<'_>, d: &Decision) -> ApiResult<()> {
        let review = match attention_intake::get_type_review(tx, &d.workspace_id, &d.subject_id)? {
            Some(row) => Some(row),
            None => attention_intake::get_type_review_by_decision(tx, &d.workspace_id, &d.id)?,
        };
        let Some(review) = review else {
            return Ok(());
        };
        let now = chrono::Utc::now().timestamp_millis();
        if matches!(
            d.result.get("choice").and_then(|v| v.as_str()),
            Some(ATTENTION_TYPE_REVIEW_CHOICE_DISABLE | "yes")
        ) {
            let complete_upstream = attention_intake::get_type_setting(
                tx,
                &d.workspace_id,
                &review.owner,
                &review.source_id,
                &review.candidate_type,
            )?
            .is_some_and(|row| row.complete_upstream);
            attention_intake::upsert_type_setting(
                tx,
                &d.workspace_id,
                &review.owner,
                &review.source_id,
                &review.candidate_type,
                true,
                complete_upstream,
                now,
            )?;
        }
        attention_intake::set_type_review_state(tx, &d.workspace_id, &review.id, "open", now)?;
        Ok(())
    }

    fn expire(&self, tx: &mut W<'_>, d: &Decision) -> ApiResult<()> {
        let review = match attention_intake::get_type_review(tx, &d.workspace_id, &d.subject_id)? {
            Some(row) => Some(row),
            None => attention_intake::get_type_review_by_decision(tx, &d.workspace_id, &d.id)?,
        };
        if let Some(review) = review {
            let now = chrono::Utc::now().timestamp_millis();
            attention_intake::set_type_review_state(
                tx,
                &d.workspace_id,
                &review.id,
                "expired",
                now,
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_candidate_link;

    #[test]
    fn sanitize_candidate_link_handles_utf8_boundaries_without_panicking() {
        // IDN http:// URL where byte index 8 lands inside 3-byte '例' (bytes 7..10).
        assert_eq!(
            sanitize_candidate_link(Some("http://例え.jp")),
            Some("http://例え.jp".to_owned())
        );
        assert_eq!(
            sanitize_candidate_link(Some("HTTP://例え.jp/path?q=中文#frag")),
            Some("http://例え.jp/path?q=中文#frag".to_owned())
        );
        assert_eq!(
            sanitize_candidate_link(Some("HTTPS://例え.jp")),
            Some("https://例え.jp".to_owned())
        );
        // Non-URL multi-byte inputs whose byte indices 7 and/or 8 split UTF-8 code points.
        assert_eq!(sanitize_candidate_link(Some("中文链接")), None);
        assert_eq!(sanitize_candidate_link(Some("a中文链接")), None);
        assert_eq!(sanitize_candidate_link(Some("ab中文链接")), None);
        assert_eq!(sanitize_candidate_link(Some("h中文链接")), None);
        assert_eq!(sanitize_candidate_link(Some("http://")), None);
        assert_eq!(sanitize_candidate_link(Some("https:///only-path")), None);
        assert_eq!(sanitize_candidate_link(Some("javascript:alert(1)")), None);
        assert_eq!(
            sanitize_candidate_link(Some("#/items/ST-1")),
            Some("#/items/ST-1".to_owned())
        );
    }
}
