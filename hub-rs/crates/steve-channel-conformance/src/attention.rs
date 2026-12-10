//! Attention producer conformance group (`T.attention`, `#1207`).
//!
//! Verifies the four normative invariants required of any source/intake integration that produces
//! owner to-dos and synchronizes upstream completion:
//! 1. Delivering a candidate twice yields one to-do (`dedupe_key` idempotency).
//! 2. Upstream `Done` closes the to-do with writer `source:<connection>`.
//! 3. After the owner reopens the to-do, `sync_detached` stops upstream `Done` from closing it.
//! 4. Completing in Steve writes back upstream ONLY when `supports_complete_upstream` is declared
//!    AND the owner switched write-back on.

use async_trait::async_trait;
use steve_channel_api::CapabilityGapReason;
use steve_channel_api::attention::{
    AttentionCandidate, AttentionSpec, AttentionSubmitOutcome, CandidateKind, SourceRef,
    UpstreamState,
};

use crate::{CaseReport, SkipReason, SuiteGroup};

/// Returns skipped reports for all four `T.attention` cases when a driver/harness does not
/// declare attention candidate support.
pub fn skipped_cases(gap: CapabilityGapReason) -> Vec<CaseReport> {
    [
        "duplicate_candidate_yields_single_todo",
        "upstream_done_closes_todo",
        "reopened_todo_ignores_upstream_done",
        "write_back_only_when_declared_and_enabled",
    ]
    .into_iter()
    .map(|name| {
        CaseReport::skip(
            SuiteGroup::TAttention,
            name,
            SkipReason::CapabilityUnavailable(gap.clone()),
        )
    })
    .collect()
}

/// Observed state of a single to-do inspected by the attention conformance suite.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedTodo {
    pub id: String,
    pub state: String,
    pub writer: String,
    pub sync_detached: bool,
}

/// Target surface exercised by [`run_attention_conformance`]. Implemented by in-memory reference
/// doubles and by the Hub's real intake gate + storage contract.
#[async_trait]
pub trait AttentionConformanceTarget: Send + Sync {
    /// Returns the source's declared [`AttentionSpec`].
    fn spec(&self) -> AttentionSpec;

    /// Source reference bound to the test connection.
    fn source_ref(&self) -> SourceRef;

    /// Deterministic owner member id receiving the inferred to-dos.
    fn owner_user_id(&self) -> &str;

    /// Delivers a candidate through the shared intake gate.
    async fn submit(&self, candidate: AttentionCandidate)
    -> Result<AttentionSubmitOutcome, String>;

    /// Counts open + closed to-dos matching `(source.connection_key(), dedupe_key)`.
    async fn count_by_dedupe(&self, dedupe_key: &str) -> Result<usize, String>;

    /// Reads the current persisted to-do snapshot by id.
    async fn get_todo(&self, todo_id: &str) -> Result<Option<ObservedTodo>, String>;

    /// Simulates the owner completing or reopening a to-do in Steve.
    async fn owner_set_state(&self, todo_id: &str, state: &str) -> Result<(), String>;

    /// Updates the owner's `complete_upstream` opt-in switch for `candidate_type`.
    async fn set_complete_upstream(
        &self,
        candidate_type: &str,
        enabled: bool,
    ) -> Result<(), String>;

    /// Overrides whether the source declares `supports_complete_upstream` (if supported by harness)
    /// and returns total upstream write-back invocations recorded for `dedupe_key`.
    async fn set_declared_complete_upstream(&self, supported: bool) -> Result<(), String>;

    /// Total upstream completion write-backs executed for `dedupe_key`.
    async fn write_back_count(&self, dedupe_key: &str) -> Result<usize, String>;
}

fn sample_candidate(
    target: &dyn AttentionConformanceTarget,
    dedupe_key: &str,
    candidate_type: &str,
    title: &str,
    upstream: UpstreamState,
) -> AttentionCandidate {
    AttentionCandidate {
        source: target.source_ref(),
        dedupe_key: dedupe_key.to_owned(),
        candidate_type: candidate_type.to_owned(),
        kind: CandidateKind::OwnerTodo,
        title: title.to_owned(),
        owner_user_id: target.owner_user_id().to_owned(),
        requester: None,
        due: None,
        upstream,
        link: Some("https://example.test/items/1".into()),
        link_label: Some("example#1".into()),
        closed_label: Some(target.spec().source_label),
        inferred_kind: None,
    }
}

/// Runs all four `T.attention` conformance cases against `target`.
pub async fn run_attention_conformance(target: &dyn AttentionConformanceTarget) -> Vec<CaseReport> {
    let spec = target.spec();
    let candidate_type = match spec.candidate_types.first() {
        Some(ct) => ct.id.clone(),
        None => {
            return vec![CaseReport::fail(
                SuiteGroup::TAttention,
                "spec_declares_candidate_type",
                "AttentionSpec.candidate_types must declare at least one candidate type",
            )];
        }
    };
    let expected_writer = format!("source:{}", target.source_ref().connection_key());

    vec![
        case_duplicate_yields_one(target, &candidate_type).await,
        case_upstream_done_closes(target, &candidate_type, &expected_writer).await,
        case_reopen_detaches_upstream_done(target, &candidate_type, &expected_writer).await,
        case_write_back_requires_declaration_and_opt_in(target, &candidate_type).await,
    ]
}

async fn case_duplicate_yields_one(
    target: &dyn AttentionConformanceTarget,
    candidate_type: &str,
) -> CaseReport {
    const NAME: &str = "duplicate_candidate_yields_single_todo";
    let key = "conf:dup:1";
    let first = match target
        .submit(sample_candidate(
            target,
            key,
            candidate_type,
            "Review PR #1",
            UpstreamState::Open,
        ))
        .await
    {
        Ok(AttentionSubmitOutcome::Created { todo_id }) => todo_id,
        other => {
            return CaseReport::fail(
                SuiteGroup::TAttention,
                NAME,
                format!("expected Created on first delivery, got {other:?}"),
            );
        }
    };
    match target
        .submit(sample_candidate(
            target,
            key,
            candidate_type,
            "Review PR #1 (reminder)",
            UpstreamState::Open,
        ))
        .await
    {
        Ok(AttentionSubmitOutcome::Deduped {
            todo_id: Some(ref second),
        }) if second == &first => {}
        other => {
            return CaseReport::fail(
                SuiteGroup::TAttention,
                NAME,
                format!("expected Deduped({first}) on repeat delivery, got {other:?}"),
            );
        }
    }
    match target.count_by_dedupe(key).await {
        Ok(1) => CaseReport::pass(SuiteGroup::TAttention, NAME),
        other => CaseReport::fail(
            SuiteGroup::TAttention,
            NAME,
            format!("expected exactly 1 todo for `{key}`, got {other:?}"),
        ),
    }
}

async fn case_upstream_done_closes(
    target: &dyn AttentionConformanceTarget,
    candidate_type: &str,
    expected_writer: &str,
) -> CaseReport {
    const NAME: &str = "upstream_done_closes_todo";
    let key = "conf:done:1";
    let todo_id = match target
        .submit(sample_candidate(
            target,
            key,
            candidate_type,
            "Review PR #2",
            UpstreamState::Open,
        ))
        .await
    {
        Ok(AttentionSubmitOutcome::Created { todo_id }) => todo_id,
        other => {
            return CaseReport::fail(
                SuiteGroup::TAttention,
                NAME,
                format!("expected Created, got {other:?}"),
            );
        }
    };
    match target
        .submit(sample_candidate(
            target,
            key,
            candidate_type,
            "Review PR #2",
            UpstreamState::Done,
        ))
        .await
    {
        Ok(AttentionSubmitOutcome::Closed {
            todo_id: ref closed_id,
            ref state,
        }) if closed_id == &todo_id && state == "done" => {}
        other => {
            return CaseReport::fail(
                SuiteGroup::TAttention,
                NAME,
                format!("expected Closed(done), got {other:?}"),
            );
        }
    }
    match target.get_todo(&todo_id).await {
        Ok(Some(td)) if td.state == "done" && td.writer == expected_writer => {
            CaseReport::pass(SuiteGroup::TAttention, NAME)
        }
        other => CaseReport::fail(
            SuiteGroup::TAttention,
            NAME,
            format!("expected done todo with writer `{expected_writer}`, got {other:?}"),
        ),
    }
}

async fn case_reopen_detaches_upstream_done(
    target: &dyn AttentionConformanceTarget,
    candidate_type: &str,
    expected_writer: &str,
) -> CaseReport {
    const NAME: &str = "reopened_todo_ignores_upstream_done";
    let key = "conf:reopen:1";
    let todo_id = match target
        .submit(sample_candidate(
            target,
            key,
            candidate_type,
            "Review PR #3",
            UpstreamState::Open,
        ))
        .await
    {
        Ok(AttentionSubmitOutcome::Created { todo_id }) => todo_id,
        other => {
            return CaseReport::fail(
                SuiteGroup::TAttention,
                NAME,
                format!("expected Created, got {other:?}"),
            );
        }
    };
    if let Err(err) = target
        .submit(sample_candidate(
            target,
            key,
            candidate_type,
            "Review PR #3",
            UpstreamState::Done,
        ))
        .await
    {
        return CaseReport::fail(SuiteGroup::TAttention, NAME, err);
    }
    if let Err(err) = target.owner_set_state(&todo_id, "open").await {
        return CaseReport::fail(SuiteGroup::TAttention, NAME, err);
    }
    match target.get_todo(&todo_id).await {
        Ok(Some(td)) if td.state == "open" && td.sync_detached => {}
        other => {
            return CaseReport::fail(
                SuiteGroup::TAttention,
                NAME,
                format!("expected reopened todo with sync_detached=true, got {other:?}"),
            );
        }
    }
    match target
        .submit(sample_candidate(
            target,
            key,
            candidate_type,
            "Review PR #3",
            UpstreamState::Done,
        ))
        .await
    {
        Ok(AttentionSubmitOutcome::Detached { todo_id: ref id }) if id == &todo_id => {}
        other => {
            return CaseReport::fail(
                SuiteGroup::TAttention,
                NAME,
                format!("expected Detached after owner reopen, got {other:?}"),
            );
        }
    }
    match target.get_todo(&todo_id).await {
        Ok(Some(td)) if td.state == "open" && td.writer != expected_writer => {
            CaseReport::pass(SuiteGroup::TAttention, NAME)
        }
        other => CaseReport::fail(
            SuiteGroup::TAttention,
            NAME,
            format!("owner reopen must stay open against repeat upstream Done, got {other:?}"),
        ),
    }
}

async fn case_write_back_requires_declaration_and_opt_in(
    target: &dyn AttentionConformanceTarget,
    candidate_type: &str,
) -> CaseReport {
    const NAME: &str = "write_back_only_when_declared_and_enabled";

    // 1. Not declared -> no write-back even if owner opt-in cannot/is attempted off.
    if let Err(err) = target.set_declared_complete_upstream(false).await {
        return CaseReport::fail(SuiteGroup::TAttention, NAME, err);
    }
    let key_undeclared = "conf:wb:undeclared";
    let id1 = match target
        .submit(sample_candidate(
            target,
            key_undeclared,
            candidate_type,
            "Task A",
            UpstreamState::Open,
        ))
        .await
    {
        Ok(AttentionSubmitOutcome::Created { todo_id }) => todo_id,
        other => {
            return CaseReport::fail(
                SuiteGroup::TAttention,
                NAME,
                format!("expected Created for undeclared case, got {other:?}"),
            );
        }
    };
    if let Err(err) = target.owner_set_state(&id1, "done").await {
        return CaseReport::fail(SuiteGroup::TAttention, NAME, err);
    }
    if target.write_back_count(key_undeclared).await != Ok(0) {
        return CaseReport::fail(
            SuiteGroup::TAttention,
            NAME,
            "write-back must NOT occur when supports_complete_upstream is false",
        );
    }

    // 2. Declared, but owner switch OFF -> no write-back.
    if let Err(err) = target.set_declared_complete_upstream(true).await {
        return CaseReport::fail(SuiteGroup::TAttention, NAME, err);
    }
    if let Err(err) = target.set_complete_upstream(candidate_type, false).await {
        return CaseReport::fail(SuiteGroup::TAttention, NAME, err);
    }
    let key_off = "conf:wb:off";
    let id2 = match target
        .submit(sample_candidate(
            target,
            key_off,
            candidate_type,
            "Task B",
            UpstreamState::Open,
        ))
        .await
    {
        Ok(AttentionSubmitOutcome::Created { todo_id }) => todo_id,
        other => {
            return CaseReport::fail(
                SuiteGroup::TAttention,
                NAME,
                format!("expected Created for opt-out case, got {other:?}"),
            );
        }
    };
    if let Err(err) = target.owner_set_state(&id2, "done").await {
        return CaseReport::fail(SuiteGroup::TAttention, NAME, err);
    }
    if target.write_back_count(key_off).await != Ok(0) {
        return CaseReport::fail(
            SuiteGroup::TAttention,
            NAME,
            "write-back must NOT occur when owner switch is off",
        );
    }

    // 3. Declared AND owner switch ON -> exactly one write-back.
    if let Err(err) = target.set_complete_upstream(candidate_type, true).await {
        return CaseReport::fail(SuiteGroup::TAttention, NAME, err);
    }
    let key_on = "conf:wb:on";
    let id3 = match target
        .submit(sample_candidate(
            target,
            key_on,
            candidate_type,
            "Task C",
            UpstreamState::Open,
        ))
        .await
    {
        Ok(AttentionSubmitOutcome::Created { todo_id }) => todo_id,
        other => {
            return CaseReport::fail(
                SuiteGroup::TAttention,
                NAME,
                format!("expected Created for opt-in case, got {other:?}"),
            );
        }
    };
    if let Err(err) = target.owner_set_state(&id3, "done").await {
        return CaseReport::fail(SuiteGroup::TAttention, NAME, err);
    }
    match target.write_back_count(key_on).await {
        Ok(1) => CaseReport::pass(SuiteGroup::TAttention, NAME),
        other => CaseReport::fail(
            SuiteGroup::TAttention,
            NAME,
            format!("expected exactly 1 write-back when declared and enabled, got {other:?}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CaseVerdict;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use steve_channel_api::attention::CandidateType;

    #[derive(Default)]
    struct State {
        declared_write_back: bool,
        opt_in: HashMap<String, bool>,
        todos: Vec<(String, String, ObservedTodo)>, // (dedupe_key, candidate_type, row)
        write_backs: HashMap<String, usize>,
    }

    struct ReferenceTarget {
        state: Mutex<State>,
    }

    #[async_trait]
    impl AttentionConformanceTarget for ReferenceTarget {
        fn spec(&self) -> AttentionSpec {
            AttentionSpec {
                source_id: "reference".into(),
                source_label: "Reference".into(),
                candidate_types: vec![CandidateType {
                    id: "task_assigned".into(),
                    label: "Task assigned".into(),
                    description: None,
                    default_enabled: true,
                }],
                supports_state_sync: true,
                supports_complete_upstream: self.state.lock().unwrap().declared_write_back,
            }
        }

        fn source_ref(&self) -> SourceRef {
            SourceRef::FlowSource {
                connection_id: Some("conn_ref".into()),
                source: "reference".into(),
                scope_ext_id: Some("board_1".into()),
            }
        }

        fn owner_user_id(&self) -> &str {
            "usr_owner"
        }

        async fn submit(
            &self,
            candidate: AttentionCandidate,
        ) -> Result<AttentionSubmitOutcome, String> {
            let mut st = self.state.lock().unwrap();
            let writer = format!("source:{}", candidate.source.connection_key());
            if let Some((_, _, row)) = st
                .todos
                .iter_mut()
                .find(|(k, _, _)| k == &candidate.dedupe_key)
            {
                return Ok(match candidate.upstream {
                    UpstreamState::Open => AttentionSubmitOutcome::Deduped {
                        todo_id: Some(row.id.clone()),
                    },
                    UpstreamState::Done | UpstreamState::Cancelled => {
                        if row.sync_detached {
                            AttentionSubmitOutcome::Detached {
                                todo_id: row.id.clone(),
                            }
                        } else {
                            let target_state = if candidate.upstream == UpstreamState::Done {
                                "done"
                            } else {
                                "dropped"
                            };
                            row.state = target_state.into();
                            row.writer = writer;
                            AttentionSubmitOutcome::Closed {
                                todo_id: row.id.clone(),
                                state: target_state.into(),
                            }
                        }
                    }
                });
            }
            let id = format!("td_{}", st.todos.len() + 1);
            st.todos.push((
                candidate.dedupe_key,
                candidate.candidate_type,
                ObservedTodo {
                    id: id.clone(),
                    state: "open".into(),
                    writer,
                    sync_detached: false,
                },
            ));
            Ok(AttentionSubmitOutcome::Created { todo_id: id })
        }

        async fn count_by_dedupe(&self, dedupe_key: &str) -> Result<usize, String> {
            Ok(self
                .state
                .lock()
                .unwrap()
                .todos
                .iter()
                .filter(|(k, _, _)| k == dedupe_key)
                .count())
        }

        async fn get_todo(&self, todo_id: &str) -> Result<Option<ObservedTodo>, String> {
            Ok(self
                .state
                .lock()
                .unwrap()
                .todos
                .iter()
                .find(|(_, _, r)| r.id == todo_id)
                .map(|(_, _, r)| r.clone()))
        }

        async fn owner_set_state(&self, todo_id: &str, state: &str) -> Result<(), String> {
            let mut st = self.state.lock().unwrap();
            let declared = st.declared_write_back;
            let opt_in = st.opt_in.clone();
            let mut wb_key = None;
            if let Some((dk, ct, row)) = st.todos.iter_mut().find(|(_, _, r)| r.id == todo_id) {
                if row.state != "open" && state == "open" && row.writer.starts_with("source:") {
                    row.sync_detached = true;
                }
                row.state = state.into();
                row.writer = "usr_owner".into();
                if state == "done" && declared && opt_in.get(ct).copied().unwrap_or(false) {
                    wb_key = Some(dk.clone());
                }
            }
            if let Some(k) = wb_key {
                *st.write_backs.entry(k).or_insert(0) += 1;
            }
            Ok(())
        }

        async fn set_complete_upstream(
            &self,
            candidate_type: &str,
            enabled: bool,
        ) -> Result<(), String> {
            self.state
                .lock()
                .unwrap()
                .opt_in
                .insert(candidate_type.to_owned(), enabled);
            Ok(())
        }

        async fn set_declared_complete_upstream(&self, supported: bool) -> Result<(), String> {
            self.state.lock().unwrap().declared_write_back = supported;
            Ok(())
        }

        async fn write_back_count(&self, dedupe_key: &str) -> Result<usize, String> {
            Ok(self
                .state
                .lock()
                .unwrap()
                .write_backs
                .get(dedupe_key)
                .copied()
                .unwrap_or(0))
        }
    }

    #[tokio::test]
    async fn attention_conformance_group_passes_against_reference_target() {
        let target = ReferenceTarget {
            state: Mutex::new(State::default()),
        };
        let reports = run_attention_conformance(&target).await;
        assert_eq!(reports.len(), 4);
        for rep in &reports {
            assert_eq!(rep.group, SuiteGroup::TAttention);
            assert!(
                matches!(rep.verdict, CaseVerdict::Passed),
                "case `{}` failed: {:?}",
                rep.name,
                rep.verdict
            );
        }
    }
}
