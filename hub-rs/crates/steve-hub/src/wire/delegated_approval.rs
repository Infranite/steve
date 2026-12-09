//! Layer 2 background evaluator for「替我审批」: evaluates eligible open owner decision cards
//! against hard red lines and the smart model gateway, settling high-confidence decisions and
//! failing closed to the owner otherwise.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use metrics::{counter, histogram};
use serde_json::Value;
use steve_core::Core;
use steve_core::delegated_approval::{
    CandidateClassification, EVAL_TIMEOUT, MAX_BATCH_PER_PASS, PromptContext, RedLineCheck,
    RedLineInput, VerdictDecision, build_prompt, check_red_lines, classify_decision,
    parse_and_gate,
};
use steve_core::gateway::ThinkTools;
use steve_core::{CoreError, Tier};
use steve_store::{Decision, Item, Store, delegated_approval, node_write};
use steve_types::{
    DelegatedApprovalCategory, DelegatedApprovalOutcome, DelegatedApprovalPolicy,
    DelegatedApprovalRecord,
};

/// Maximum fallback wait between sweeps when no watched SQLite table committed a change.
const FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(15);
/// Base in-process backoff after a local SQLite write failure so transient store errors never loop hot.
const STORAGE_BACKOFF_BASE: Duration = Duration::from_secs(15);
/// Cap on exponential in-process pause after consecutive local store failures.
const STORAGE_BREAKER_PAUSE: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, Default)]
struct StorageFailureState {
    consecutive_errors: u32,
    paused_until: Option<Instant>,
}

#[derive(Clone)]
pub(crate) struct DelegatedApprovalWorker {
    db: Store,
    core: Core,
    storage_failures: Arc<Mutex<HashMap<String, StorageFailureState>>>,
}

struct PreparedCandidate {
    decision: Decision,
    category: DelegatedApprovalCategory,
    item: Option<Item>,
    prompt_ctx: PromptContext,
    runtime_request: Option<Value>,
}

impl DelegatedApprovalWorker {
    pub(crate) fn new(db: Store, core: Core) -> Self {
        Self {
            db,
            core,
            storage_failures: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(crate) fn task(self) -> steve_runtime::Task {
        steve_runtime::spawn("delegated_approval.worker", async move {
            let wake = self.db.commit_wake(&[
                "decisions",
                "delegated_approval_policies",
                "delegated_approval_breaker",
                "runtime_permissions",
                "runtime_attempts",
                "runtime_turn_progress",
            ]);
            let mut fallback = tokio::time::interval(FALLBACK_POLL_INTERVAL);
            fallback.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = wake.notified() => {}
                    _ = fallback.tick() => {}
                }
                self.run_once().await;
            }
        })
    }

    fn is_storage_paused(&self, ws: &str) -> bool {
        let now = Instant::now();
        let mut guard = self
            .storage_failures
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match guard.get(ws).and_then(|s| s.paused_until) {
            Some(until) if until > now => true,
            Some(_) => {
                guard.remove(ws);
                false
            }
            None => false,
        }
    }

    fn record_storage_failure(&self, ws: &str, err: &str) {
        counter!("steve_delegated_approval_storage_errors_total").increment(1);
        tracing::warn!(workspace = %ws, error = %err, "delegated_approval: store error; pausing workspace temporarily");
        let now = Instant::now();
        let mut guard = self
            .storage_failures
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(ws.to_owned()).or_default();
        entry.consecutive_errors = entry.consecutive_errors.saturating_add(1);
        let shift = entry.consecutive_errors.saturating_sub(1).min(4);
        let backoff = STORAGE_BACKOFF_BASE
            .saturating_mul(1u32.checked_shl(shift).unwrap_or(u32::MAX))
            .min(STORAGE_BREAKER_PAUSE);
        entry.paused_until = Some(now + backoff);
    }

    fn clear_storage_failures(&self, ws: &str) {
        let mut guard = self
            .storage_failures
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.remove(ws);
    }

    /// Evaluates at most one bounded batch per enabled workspace. Exposed to `crate` tests for
    /// deterministic single-pass verification.
    pub(crate) async fn run_once(&self) -> usize {
        let Ok(workspaces) = tokio::task::spawn_blocking({
            let db = self.db.clone();
            move || db.read(|r| delegated_approval::enabled_workspaces(r))
        })
        .await
        .unwrap_or_else(|e| Err(steve_store::StoreError::Storage(e.to_string()))) else {
            counter!("steve_delegated_approval_storage_errors_total").increment(1);
            return 0;
        };

        let mut handled = 0;
        for ws in workspaces {
            handled += self.run_workspace(&ws).await;
        }
        handled
    }

    async fn run_workspace(&self, ws: &str) -> usize {
        if self.is_storage_paused(ws) {
            return 0;
        }
        let db = self.db.clone();
        let ws_owned = ws.to_owned();
        let prep = tokio::task::spawn_blocking(move || prepare_workspace(&db, &ws_owned))
            .await
            .unwrap_or_else(|e| Err(steve_store::StoreError::Storage(e.to_string())));
        let batch = match prep {
            Ok(Some(batch)) => {
                self.clear_storage_failures(ws);
                batch
            }
            Ok(None) => return 0,
            Err(e) => {
                self.record_storage_failure(ws, &e.to_string());
                return 0;
            }
        };

        let mut handled = 0;
        for item in batch {
            let fresh = tokio::task::spawn_blocking({
                let db = self.db.clone();
                let ws_owned = ws.to_owned();
                move || {
                    db.read::<_, steve_store::StoreError>(|r| {
                        Ok((
                            delegated_approval::policy(r, &ws_owned)?,
                            delegated_approval::breaker(r, &ws_owned)?,
                        ))
                    })
                }
            })
            .await
            .unwrap_or_else(|e| Err(steve_store::StoreError::Storage(e.to_string())));
            let policy = match fresh {
                Ok((p, b)) => {
                    if !p.enabled || b.tripped {
                        break;
                    }
                    if !p.categories.allows(item.category) {
                        continue;
                    }
                    p
                }
                Err(e) => {
                    self.record_storage_failure(ws, &e.to_string());
                    break;
                }
            };
            handled += 1;
            let stop_workspace = self.evaluate_candidate(ws, &policy, item).await;
            if stop_workspace {
                break;
            }
        }
        handled
    }

    /// Returns `true` when the workspace circuit breaker tripped or store pause engaged.
    async fn evaluate_candidate(
        &self,
        ws: &str,
        policy: &DelegatedApprovalPolicy,
        cand: PreparedCandidate,
    ) -> bool {
        let PreparedCandidate {
            decision: d,
            category,
            item,
            prompt_ctx,
            runtime_request,
        } = cand;
        let now = steve_store::now();

        if let RedLineCheck::Blocked { rule_code, reason } = check_red_lines(
            category,
            &d,
            &RedLineInput {
                item: item.as_ref(),
                item_goal: prompt_ctx.item_goal.as_deref(),
                runtime_request: runtime_request.as_ref(),
            },
        ) {
            let record = DelegatedApprovalRecord {
                decision_id: d.id.clone(),
                item_id: d.item_id.clone(),
                category,
                outcome: DelegatedApprovalOutcome::BlockedRedLine,
                choice: None,
                confidence_pct: None,
                reason,
                rule_code: Some(rule_code.to_owned()),
                model: None,
                created_at: now,
            };
            let ok = self
                .record_guarded_attempt(ws, category, None, &record)
                .await;
            if ok == Some(true) {
                record_eval_metric(category, DelegatedApprovalOutcome::BlockedRedLine);
            }
            return ok.is_none();
        }

        if category == DelegatedApprovalCategory::Acceptance
            && let Some(item_id) = d.item_id.as_deref()
        {
            let guard_res = self.core.branch_delivery_guard_async(item_id).await;
            let blocked_reason: Option<String> = match guard_res {
                Ok(g) => g.blocked_reason(),
                Err(e) => Some(format!("branch push/PR verification errored ({e})")),
            };
            if let Some(reason) = blocked_reason {
                let record = DelegatedApprovalRecord {
                    decision_id: d.id.clone(),
                    item_id: d.item_id.clone(),
                    category,
                    outcome: DelegatedApprovalOutcome::BlockedRedLine,
                    choice: None,
                    confidence_pct: None,
                    reason,
                    rule_code: Some("unpushed_branch_without_pr".to_owned()),
                    model: None,
                    created_at: now,
                };
                let ok = self
                    .record_guarded_attempt(ws, category, None, &record)
                    .await;
                if ok == Some(true) {
                    record_eval_metric(category, DelegatedApprovalOutcome::BlockedRedLine);
                }
                return ok.is_none();
            }
        }

        let prompt = build_prompt(category, &d, &prompt_ctx, policy.min_confidence_pct);
        let started = Instant::now();
        let call = async {
            let gw = self.core.gateway();
            gw.call(&prompt, Tier::Smart, EVAL_TIMEOUT, &ThinkTools::None)
                .await
        };
        let gw_res = match d.item_id.as_deref() {
            Some(iid) => {
                steve_core::stats::tagged(
                    "delegated_approval",
                    ws,
                    steve_core::stats::for_item(iid, call),
                )
                .await
            }
            None => steve_core::stats::tagged("delegated_approval", ws, call).await,
        };
        histogram!(
            "steve_delegated_approval_latency_seconds",
            "category" => category.as_str(),
        )
        .record(started.elapsed().as_secs_f64());

        let printed = match gw_res {
            Ok(p) => p,
            Err(e) => {
                return self
                    .handle_eval_error(ws, &d, category, &e.to_string(), None, now)
                    .await;
            }
        };
        let model = printed
            .reported_model
            .filter(|m| !m.is_empty())
            .or_else(|| (!printed.model.is_empty()).then_some(printed.model));

        // Re-check policy & breaker right after the async gateway call so mid-flight owner edits
        // (disable, category removal, threshold raise, breaker trip) take effect before settlement.
        let live_state = tokio::task::spawn_blocking({
            let db = self.db.clone();
            let ws_owned = ws.to_owned();
            move || {
                db.read::<_, steve_store::StoreError>(|r| {
                    Ok((
                        delegated_approval::policy(r, &ws_owned)?,
                        delegated_approval::breaker(r, &ws_owned)?,
                    ))
                })
            }
        })
        .await
        .unwrap_or_else(|e| Err(steve_store::StoreError::Storage(e.to_string())));
        let live_policy = match live_state {
            Ok((p, b)) => {
                if !p.enabled || b.tripped {
                    return true;
                }
                if !p.categories.allows(category) {
                    return false;
                }
                p
            }
            Err(e) => {
                self.record_storage_failure(ws, &e.to_string());
                return true;
            }
        };

        let eval = match parse_and_gate(category, &d, &printed.text, live_policy.min_confidence_pct)
        {
            Ok(ev) => ev,
            Err(e) => {
                return self
                    .handle_eval_error(ws, &d, category, &e, model, now)
                    .await;
            }
        };

        match eval.decision {
            VerdictDecision::Escalate => {
                let record = DelegatedApprovalRecord {
                    decision_id: d.id.clone(),
                    item_id: d.item_id.clone(),
                    category,
                    outcome: DelegatedApprovalOutcome::Escalated,
                    choice: None,
                    confidence_pct: Some(eval.confidence_pct),
                    reason: eval.reason,
                    rule_code: None,
                    model,
                    created_at: now,
                };
                match self
                    .record_guarded_attempt(ws, category, None, &record)
                    .await
                {
                    Some(true) => {
                        record_eval_metric(category, DelegatedApprovalOutcome::Escalated);
                        false
                    }
                    Some(false) => false,
                    None => true,
                }
            }
            VerdictDecision::Settle {
                outcome,
                choice,
                text,
            } => {
                let record = DelegatedApprovalRecord {
                    decision_id: d.id.clone(),
                    item_id: d.item_id.clone(),
                    category,
                    outcome,
                    choice: Some(choice.clone()),
                    confidence_pct: Some(eval.confidence_pct),
                    reason: eval.reason,
                    rule_code: None,
                    model,
                    created_at: now,
                };
                let settle_res = match self
                    .core
                    .git_before_decision_async(
                        steve_core::DecisionGitCaller::Delegated {
                            ws,
                            category,
                            confidence_pct: record.confidence_pct,
                        },
                        &d.id,
                        Some(d.revision),
                        &choice,
                    )
                    .await
                {
                    Ok(()) => tokio::task::spawn_blocking({
                        let core = self.core.clone();
                        let ws = ws.to_owned();
                        let id = d.id.clone();
                        let choice = choice.clone();
                        let text = text.clone();
                        let record = record.clone();
                        move || {
                            core.settle_delegated_decision_after_git(
                                &ws,
                                &id,
                                d.revision,
                                category,
                                &choice,
                                (!text.is_empty()).then_some(text.as_str()),
                                &record,
                            )
                        }
                    })
                    .await
                    .unwrap_or_else(|e| Err(CoreError::Msg(e.to_string()))),
                    Err(e) => Err(e),
                };

                match settle_res {
                    Ok(_) => {
                        self.clear_storage_failures(ws);
                        record_eval_metric(category, outcome);
                        false
                    }
                    // Concurrent owner/runtime action or mid-flight policy disable moved/blocked
                    // settlement cleanly: skip without incrementing breaker errors.
                    Err(CoreError::DelegatedRedLineBlocked { rule_code, reason }) => {
                        let blocked = DelegatedApprovalRecord {
                            decision_id: d.id.clone(),
                            item_id: d.item_id.clone(),
                            category,
                            outcome: DelegatedApprovalOutcome::BlockedRedLine,
                            choice: None,
                            confidence_pct: None,
                            reason,
                            rule_code: Some(rule_code.to_owned()),
                            model: record.model,
                            created_at: now,
                        };
                        let ok = self
                            .record_guarded_attempt(ws, category, None, &blocked)
                            .await;
                        if ok == Some(true) {
                            record_eval_metric(category, DelegatedApprovalOutcome::BlockedRedLine);
                        }
                        ok.is_none()
                    }
                    Err(CoreError::Status(409, _))
                    | Err(CoreError::Store(steve_store::StoreError::Conflict(_))) => false,
                    Err(CoreError::Store(steve_store::StoreError::Storage(s))) => {
                        self.record_storage_failure(ws, &s);
                        true
                    }
                    Err(e) => {
                        self.handle_eval_error(ws, &d, category, &e.to_string(), record.model, now)
                            .await
                    }
                }
            }
        }
    }

    /// Commits a non-settlement ledger entry only while policy/breaker remain active.
    ///
    /// Returns `Some(true)` if committed, `Some(false)` if skipped due to mid-flight policy/breaker
    /// deactivation, and `None` on local store error (engaging workspace backoff pause).
    async fn record_guarded_attempt(
        &self,
        ws: &str,
        category: DelegatedApprovalCategory,
        min_confidence: Option<u8>,
        record: &DelegatedApprovalRecord,
    ) -> Option<bool> {
        let db = self.db.clone();
        let ws_owned = ws.to_owned();
        let record = record.clone();
        let res = tokio::task::spawn_blocking(move || {
            db.write::<_, steve_store::StoreError>(|w| {
                if !delegated_approval::is_active_for(w, &ws_owned, category, min_confidence)? {
                    return Ok(false);
                }
                delegated_approval::record_attempt(w, &ws_owned, &record)?;
                if matches!(record.outcome, DelegatedApprovalOutcome::Escalated) {
                    delegated_approval::clear_errors(w, &ws_owned, record.created_at)?;
                }
                Ok(true)
            })
        })
        .await
        .unwrap_or_else(|e| Err(steve_store::StoreError::Storage(e.to_string())));

        match res {
            Ok(committed) => {
                self.clear_storage_failures(ws);
                Some(committed)
            }
            Err(e) => {
                self.record_storage_failure(ws, &e.to_string());
                None
            }
        }
    }

    async fn handle_eval_error(
        &self,
        ws: &str,
        d: &Decision,
        category: DelegatedApprovalCategory,
        err: &str,
        model: Option<String>,
        now: i64,
    ) -> bool {
        let record = DelegatedApprovalRecord {
            decision_id: d.id.clone(),
            item_id: d.item_id.clone(),
            category,
            outcome: DelegatedApprovalOutcome::Error,
            choice: None,
            confidence_pct: None,
            reason: err.chars().take(400).collect(),
            rule_code: None,
            model,
            created_at: now,
        };
        let res = tokio::task::spawn_blocking({
            let db = self.db.clone();
            let ws_owned = ws.to_owned();
            let err_owned = err.to_owned();
            move || {
                match db.write::<_, steve_store::StoreError>(|w| {
                    delegated_approval::record_attempt(w, &ws_owned, &record)?;
                    let b = delegated_approval::record_error(w, &ws_owned, &err_owned, now)?;
                    Ok(b.tripped)
                }) {
                    Ok(tripped) => Ok(tripped),
                    Err(primary_err) => {
                        // Even if the ledger insert conflicts (e.g., duplicate decision row), still
                        // advance the consecutive-error breaker in a standalone write.
                        db.write::<_, steve_store::StoreError>(|w| {
                            let b =
                                delegated_approval::record_error(w, &ws_owned, &err_owned, now)?;
                            Ok(b.tripped)
                        })
                        .map_err(|_| primary_err)
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|e| Err(steve_store::StoreError::Storage(e.to_string())));

        record_eval_metric(category, DelegatedApprovalOutcome::Error);
        match res {
            Ok(tripped) => {
                self.clear_storage_failures(ws);
                if tripped {
                    counter!("steve_delegated_approval_breaker_trips_total").increment(1);
                }
                tripped
            }
            Err(e) => {
                // Fail closed on store failure so transient SQLite errors never spin unboundedly.
                self.record_storage_failure(ws, &e.to_string());
                true
            }
        }
    }
}

fn record_eval_metric(category: DelegatedApprovalCategory, outcome: DelegatedApprovalOutcome) {
    counter!(
        "steve_delegated_approval_evaluations_total",
        "category" => category.as_str(),
        "outcome" => outcome.as_str(),
    )
    .increment(1);
}

fn prepare_workspace(db: &Store, ws: &str) -> steve_store::Result<Option<Vec<PreparedCandidate>>> {
    let now = steve_store::now();
    let (policy, breaker, raw) = db.read::<_, steve_store::StoreError>(|r| {
        let policy = delegated_approval::policy(r, ws)?;
        let breaker = delegated_approval::breaker(r, ws)?;
        if !policy.enabled || breaker.tripped {
            return Ok((policy, breaker, Vec::new()));
        }
        let cands =
            delegated_approval::candidates(r, ws, &policy.categories, now, MAX_BATCH_PER_PASS)?;
        Ok((policy, breaker, cands))
    })?;
    if !policy.enabled || breaker.tripped || raw.is_empty() {
        return Ok(None);
    }

    let mut prepared = Vec::new();
    for d in raw {
        let CandidateClassification::Eligible(category) = classify_decision(&d) else {
            continue;
        };
        if !policy.categories.allows(category) {
            continue;
        }
        // Keep transient unconfirmed cards out of the ledger so they are picked up once ready.
        let runtime_request = match category {
            DelegatedApprovalCategory::ToolCall => {
                let Some(req) =
                    db.read(|r| delegated_approval::waiting_permission_request(r, &d.id, now))?
                else {
                    continue;
                };
                Some(req)
            }
            DelegatedApprovalCategory::Stall => {
                if !db.read(|r| node_write::stall::stop_confirmed(r, &d.id))? {
                    continue;
                }
                None
            }
            _ => None,
        };
        let (item, prompt_ctx) = load_prompt_context(db, &d, runtime_request.as_ref());
        prepared.push(PreparedCandidate {
            decision: d,
            category,
            item,
            prompt_ctx,
            runtime_request,
        });
    }
    Ok(Some(prepared))
}

fn load_prompt_context(
    db: &Store,
    d: &Decision,
    runtime_request: Option<&Value>,
) -> (Option<Item>, PromptContext) {
    let runtime_req_str = runtime_request.and_then(|v| serde_json::to_string(v).ok());
    let Some(item_id) = d.item_id.as_deref() else {
        return (
            None,
            PromptContext {
                runtime_request: runtime_req_str,
                ..PromptContext::default()
            },
        );
    };
    let item = db.items().get(item_id).ok().flatten();
    let item_goal = db.items().goal(item_id).ok().filter(|s| !s.is_empty());
    let plan_summary = item.as_ref().and_then(|i| {
        if i.plan.is_empty() {
            return None;
        }
        Some(
            i.plan
                .iter()
                .map(|p| format!("[{}] {}", if p.done { "x" } else { " " }, p.step))
                .collect::<Vec<_>>()
                .join("\n"),
        )
    });
    let ctx = PromptContext {
        item_title: item.as_ref().map(|i| i.title.clone()),
        item_goal,
        plan_summary,
        runtime_request: runtime_req_str,
    };
    (item, ctx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex, OnceLock};

    use async_trait::async_trait;
    use serde_json::json;
    use steve_core::gateway::{ModelGateway, Printed, ThinkTools};
    use steve_core::runtime::{
        Answered, Flushed, PermissionAnswer, Prompted, Released, Running, Stop,
    };
    use steve_core::{AgentRuntime, CoreConfig};
    use steve_modules::testkit::{call, caller};
    use steve_store::runtime as rt;
    use steve_store::{
        DecisionRows, DecisionSource, FileRef, NewDecision, NewItem, NewSession, NoPublisher,
        StoreError, UserRows, node_write,
    };
    use steve_types::{
        DEFAULT_DELEGATED_CONSECUTIVE_ERRORS_LIMIT, DEFAULT_DELEGATED_MIN_CONFIDENCE_PCT,
        DecisionStatus, DelegatedApprovalCategories, DelegatedApprovalStats, DelegatedApprovalView,
    };

    #[derive(Default)]
    struct MockRuntime {
        answers: Mutex<Vec<(String, Option<String>)>>,
        prompts: Mutex<Vec<(String, String)>>,
    }

    impl AgentRuntime for MockRuntime {
        fn prompt(
            &self,
            session_id: &str,
            text: &str,
            _via: &str,
            _files: &[FileRef],
        ) -> steve_core::Result<Prompted> {
            self.prompts
                .lock()
                .unwrap()
                .push((session_id.to_owned(), text.to_owned()));
            Ok(Prompted::Sent)
        }
        fn running(&self, _session_id: &str) -> Option<Running> {
            None
        }
        fn stop(&self, _turn: &Running) -> steve_core::Result<Stop> {
            Ok(Stop::NotRunning)
        }
        fn stop_after_prompt(&self, _turn: &Running) -> steve_core::Result<Stop> {
            // MockRuntime never executes live turns.
            Ok(Stop::NotRunning)
        }
        fn is_busy(&self, _session_id: &str) -> bool {
            false
        }
        fn release(&self, _session_id: &str) -> steve_core::Result<Released> {
            Ok(Released::Gone)
        }
        fn answer_permission(&self, answer: PermissionAnswer<'_>) -> steve_core::Result<Answered> {
            self.answers.lock().unwrap().push((
                answer.decision_id.to_owned(),
                answer.option().map(str::to_owned),
            ));
            Ok(Answered::Applied)
        }
        fn hold(&self, _on: bool) {}
        fn is_holding(&self) -> bool {
            false
        }
        fn running_turns(&self) -> usize {
            0
        }
        fn flush(&self, _session_id: &str, _lead: Option<(&str, &str)>) -> Flushed {
            Flushed::Empty
        }
    }

    type GwFn = Box<dyn Fn(&str) -> steve_core::Result<String> + Send + Sync>;

    struct MockGateway {
        calls: Mutex<Vec<String>>,
        script: Mutex<GwFn>,
    }

    impl MockGateway {
        fn new(
            f: impl Fn(&str) -> steve_core::Result<String> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                script: Mutex::new(Box::new(f)),
            })
        }
        fn set(&self, f: impl Fn(&str) -> steve_core::Result<String> + Send + Sync + 'static) {
            *self.script.lock().unwrap() = Box::new(f);
        }
        fn call_count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl ModelGateway for MockGateway {
        async fn call(
            &self,
            prompt: &str,
            _tier: Tier,
            _timeout: Duration,
            _tools: &ThinkTools,
        ) -> steve_core::Result<Printed> {
            self.calls.lock().unwrap().push(prompt.to_owned());
            let text = (self.script.lock().unwrap())(prompt)?;
            Ok(Printed {
                text,
                model: "mock-smart".into(),
                reported_model: Some("claude-sonnet-4".into()),
                cost_usd: None,
                ..Default::default()
            })
        }
    }

    struct WorkerFixture {
        _dir: tempfile::TempDir,
        store: Store,
        core: Core,
        rt: Arc<MockRuntime>,
        gw: Arc<MockGateway>,
        item: Item,
    }

    fn seed_worker(gw: Arc<MockGateway>) -> WorkerFixture {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.sqlite3"), NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        store
            .write(|w| {
                let now = steve_store::now();
                UserRows(w).insert("owner", "default", "sub_o", "Owner", "owner", now)?;
                UserRows(w).insert("member", "default", "sub_m", "Member", "member", now)?;
                w.members().add("default", "owner", "owner", 1)?;
                w.members().add("default", "member", "member", 2)?;
                delegated_approval::set_policy(
                    w,
                    "default",
                    "owner",
                    0,
                    true,
                    DEFAULT_DELEGATED_MIN_CONFIDENCE_PCT,
                    DelegatedApprovalCategories::default(),
                    now,
                )?;
                Ok::<_, StoreError>(())
            })
            .unwrap();
        let tag = store.tags().kinds("default").unwrap().remove(0).id;
        let item = store
            .items()
            .create(
                "default",
                &NewItem {
                    title: "Delegated test item".into(),
                    goal: "Verify safe delegated settlement".into(),
                    bot_id: String::new(),
                    project_id: None,
                    kind: None,
                    phase: None,
                    source: None,
                    parent: None,
                    tags: vec![tag],
                    requested_by: None,
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Requested {
                        by: steve_types::RequestedBy::Member { id: "me".into() },
                    },
                },
            )
            .unwrap()
            .unwrap();
        let rt = Arc::new(MockRuntime::default());
        let core = Core::new(
            steve_core::repo::Db::new(store.clone()),
            rt.clone(),
            gw.clone(),
            CoreConfig::for_home(dir.path()),
        );
        WorkerFixture {
            _dir: dir,
            store,
            core,
            rt,
            gw,
            item,
        }
    }

    fn open_card(
        store: &Store,
        key: &str,
        kind: &str,
        subject_type: &str,
        item_id: Option<&str>,
        session_id: Option<&str>,
        question: &str,
        draft: &str,
        options: Vec<&str>,
    ) -> Decision {
        store
            .write(|w| {
                let (d, opened) = DecisionRows(w).open_in(&NewDecision {
                    workspace_id: "default".into(),
                    kind: kind.into(),
                    subject_type: subject_type.into(),
                    subject_id: format!("sub_{key}"),
                    item_id: item_id.map(str::to_owned),
                    session_id: session_id.map(str::to_owned),
                    question: question.into(),
                    draft: (!draft.is_empty()).then(|| draft.to_owned()),
                    options: (!options.is_empty())
                        .then(|| options.into_iter().map(str::to_owned).collect()),
                    requested_by: "bot_1".into(),
                    question_template: None,
                    source: Some(DecisionSource::Revision {
                        revision: format!("test:{key}"),
                    }),
                    wait: None,
                    card: None,
                })?;
                assert!(opened, "expected new card {key}");
                Ok::<_, StoreError>(d)
            })
            .unwrap()
    }

    fn create_bound_turn(
        store: &Store,
        item_id: &str,
        label: &str,
        turn_id: &str,
        attempt_id: &str,
        finish_attempt: bool,
    ) -> String {
        let sess = store
            .sessions()
            .create(&NewSession {
                workspace_id: "default".into(),
                item_id: Some(item_id.to_owned()),
                bot_id: None,
                harness: "claude-code".into(),
                model: None,
                reasoning_effort: Default::default(),
                cwd: ".".into(),
                title: label.to_owned(),
                token: format!("tok_{label}"),
                ..Default::default()
            })
            .unwrap();
        store
            .queued()
            .add(&sess.id, "run step", "owner", &[])
            .unwrap();
        store
            .write(|w| {
                let now = steve_store::now();
                node_write::bind_session_in(
                    w,
                    &rt::SessionBinding {
                        session: &sess.id,
                        node: "n1",
                        workspace: &json!({}),
                        node_session: &format!("ns_{label}"),
                        config_revision: "cfg1",
                    },
                    now,
                )?;
                node_write::session_cas_in(
                    w,
                    &sess.id,
                    0,
                    &rt::SessionUpdate {
                        phase: "ready",
                        active_attempt: None,
                        release_pending: false,
                    },
                    now,
                )?;
                node_write::claim_in(w, &sess.id, turn_id, now)?;
                node_write::insert_attempt_in(
                    w,
                    &rt::NewAttempt {
                        id: attempt_id,
                        turn: turn_id,
                        ordinal: 0,
                        node: "n1",
                        operation: &format!("op_{attempt_id}"),
                        execution: &json!("exec_1"),
                        spec: &json!({}),
                        digest: "d1",
                        cancel_mode: None,
                    },
                    now,
                )?;
                if finish_attempt {
                    node_write::attempt_cas_in(w, attempt_id, 0, "finished", None, None, now)?;
                }
                Ok::<_, StoreError>(())
            })
            .unwrap();
        sess.id
    }

    fn ws_path(rel: &str) -> steve_node_api::PathRef {
        steve_node_api::PathRef {
            workspace: steve_node_api::WorkspaceRef {
                node: steve_node_api::NodeId::new("n1").unwrap(),
                id: steve_node_api::WorkspaceId::new("default").unwrap(),
            },
            rel: steve_node_api::RelPath::new(rel).unwrap(),
        }
    }

    fn perm_req_json(title: &str, action: steve_node_api::Action) -> Value {
        let req = steve_node_api::PermissionRequest {
            id: steve_node_api::PermissionId::new("perm_1").unwrap(),
            execution: steve_node_api::ExecutionRef::Turn {
                session: steve_node_api::SessionId::new("ses_1").unwrap(),
                turn: steve_node_api::TurnId::new("turn_1").unwrap(),
                attempt: steve_node_api::AttemptId::new("att_1").unwrap(),
            },
            invocation: steve_node_api::CallId::new("call_1").unwrap(),
            title: title.into(),
            action,
            preconditions: vec![],
            digest: steve_node_api::Digest::sha256(title.as_bytes()),
            choices: vec![
                steve_node_api::PermissionDecision::AllowOnce,
                steve_node_api::PermissionDecision::Reject,
            ],
            expires_at: steve_node_api::Timestamp(steve_store::now() + 60_000),
            own_pids: vec![],
        };
        serde_json::to_value(req).unwrap()
    }

    fn seed_permission_waiting(
        store: &Store,
        decision_id: &str,
        session_id: &str,
        attempt_id: &str,
        perm_id: &str,
        request: &Value,
    ) {
        store
            .write(|w| {
                let now = steve_store::now();
                node_write::insert_permission_in(
                    w,
                    &rt::NewPermission {
                        decision: decision_id,
                        node: "n1",
                        session: session_id,
                        attempt: attempt_id,
                        permission: perm_id,
                        request,
                        expires_at: now + 60_000,
                        resolver: "owner",
                    },
                    now,
                )?;
                Ok::<_, StoreError>(())
            })
            .unwrap();
    }

    fn create_item_with_session(store: &Store, label: &str) -> (String, String) {
        let tag = store.tags().kinds("default").unwrap().remove(0).id;
        let item = store
            .items()
            .create(
                "default",
                &NewItem {
                    title: format!("Item {label}"),
                    goal: format!("Verify {label}"),
                    bot_id: String::new(),
                    project_id: None,
                    kind: None,
                    phase: None,
                    source: None,
                    parent: None,
                    tags: vec![tag],
                    requested_by: None,
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Requested {
                        by: steve_types::RequestedBy::Member { id: "me".into() },
                    },
                },
            )
            .unwrap()
            .unwrap();
        let sess = store
            .sessions()
            .create(&NewSession {
                workspace_id: "default".into(),
                item_id: Some(item.id.clone()),
                bot_id: None,
                harness: "claude-code".into(),
                model: None,
                reasoning_effort: Default::default(),
                cwd: ".".into(),
                title: label.to_owned(),
                token: format!("tok_{label}"),
                ..Default::default()
            })
            .unwrap();
        (item.id, sess.id)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_evaluates_all_five_categories_and_rejects_tool_call() {
        let gw = MockGateway::new(|prompt| {
            if prompt.contains("notes.txt") {
                Ok(r#"{"action":"reject","choice":"reject_once","confidence_pct":91,"reason":"unneeded file read","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":false}"#.into())
            } else if prompt.contains("Category: tool_call") {
                assert!(
                    prompt.contains("Runtime permission detail:") && prompt.contains("git status"),
                    "missing structured permission detail in prompt: {prompt}"
                );
                Ok(r#"{"action":"approve","choice":"allow_once","confidence_pct":96,"reason":"safe read-only git status","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":false}"#.into())
            } else if prompt.contains("Category: question") {
                Ok(r#"{"action":"approve","choice":"yes","text":"Proceed as stated in goal","confidence_pct":90,"reason":"clear binary confirm aligned with goal","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":true}"#.into())
            } else if prompt.contains("Category: action") {
                Ok(r#"{"action":"reject","choice":"no","confidence_pct":89,"reason":"unauthorized action skipped by goal","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":false}"#.into())
            } else if prompt.contains("Category: stall") {
                Ok(r#"{"action":"approve","choice":"continue","confidence_pct":86,"reason":"transient pause","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":false}"#.into())
            } else if prompt.contains("Category: acceptance") {
                Ok(r#"{"action":"approve","choice":"pass","confidence_pct":94,"reason":"checks passed","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":false}"#.into())
            } else {
                Err(CoreError::Msg(format!("unexpected prompt: {prompt}")))
            }
        });
        let f = seed_worker(gw.clone());
        f.store
            .write(|w| {
                let mut cats = DelegatedApprovalCategories::default();
                cats.action = true;
                delegated_approval::set_policy(
                    w,
                    "default",
                    "owner",
                    1,
                    true,
                    DEFAULT_DELEGATED_MIN_CONFIDENCE_PCT,
                    cats,
                    steve_store::now(),
                )
            })
            .unwrap();
        let worker = DelegatedApprovalWorker::new(f.store.clone(), f.core.clone());

        let (item_tc1, _) = create_item_with_session(&f.store, "tc1_item");
        let (item_tc2, _) = create_item_with_session(&f.store, "tc2_item");
        let (item_q, s_q) = create_item_with_session(&f.store, "q_item");
        let (item_act, s_act) = create_item_with_session(&f.store, "act_item");
        let (item_stall, _) = create_item_with_session(&f.store, "stall_item");
        let (item_acc, s_acc) = create_item_with_session(&f.store, "acc_item");

        let s_perm1 = create_bound_turn(&f.store, &item_tc1, "perm1", "turn_p1", "att_p1", false);
        let s_perm2 = create_bound_turn(&f.store, &item_tc2, "perm2", "turn_p2", "att_p2", false);
        let s_stall =
            create_bound_turn(&f.store, &item_stall, "stall1", "turn_st1", "att_st1", true);

        let d_tc_allow = open_card(
            &f.store,
            "tc_allow",
            "approve",
            "tool_call",
            Some(&item_tc1),
            Some(&s_perm1),
            "Inspect repository status?",
            "git status",
            vec!["allow_once|允许一次|allow_once", "reject|拒绝|reject_once"],
        );
        let req_allow = perm_req_json(
            "Inspect repository status",
            steve_node_api::Action::Exec {
                command: "git status".into(),
                cwd: None,
                network: steve_node_api::NetworkScope::Denied,
            },
        );
        seed_permission_waiting(
            &f.store,
            &d_tc_allow.id,
            &s_perm1,
            "att_p1",
            "perm_allow",
            &req_allow,
        );

        let d_tc_reject = open_card(
            &f.store,
            "tc_reject",
            "approve",
            "tool_call",
            Some(&item_tc2),
            Some(&s_perm2),
            "Read unrelated notes?",
            "read notes.txt",
            vec!["allow_once|允许一次|allow_once", "reject|拒绝|reject_once"],
        );
        let req_reject = perm_req_json(
            "Read notes",
            steve_node_api::Action::Read {
                paths: vec![ws_path("notes.txt")],
            },
        );
        seed_permission_waiting(
            &f.store,
            &d_tc_reject.id,
            &s_perm2,
            "att_p2",
            "perm_reject",
            &req_reject,
        );

        let d_q = open_card(
            &f.store,
            "question",
            "ask",
            "question",
            Some(&item_q),
            Some(&s_q),
            "Continue verification as stated in the goal?",
            "",
            vec!["yes", "no"],
        );
        let d_act = open_card(
            &f.store,
            "action",
            "approve",
            "action",
            Some(&item_act),
            Some(&s_act),
            "Proceed with optional step?",
            "",
            vec!["yes", "no"],
        );
        let d_stall = open_card(
            &f.store,
            "stall",
            "fail",
            steve_types::orchestration::TURN_STALL,
            Some(&item_stall),
            Some(&s_stall),
            "Turn paused; continue?",
            "",
            vec!["continue", "drop"],
        );
        f.store
            .write(|w| {
                node_write::stall::save(w, "turn_st1", &json!({"summary": "paused"}))?;
                node_write::stall::bind_decision(w, "turn_st1", "att_st1", &d_stall.id)?;
                Ok::<_, StoreError>(())
            })
            .unwrap();

        let d_acc = open_card(
            &f.store,
            "accept",
            "accept",
            "item",
            Some(&item_acc),
            Some(&s_acc),
            "Accept delivery?",
            r#"{"checks":[{"name":"cargo test","passed":true}],"unfinished":[]}"#,
            vec!["pass", "rework"],
        );

        let handled = worker.run_once().await;
        assert_eq!(handled, 6);
        assert_eq!(gw.call_count(), 6);

        for id in [
            &d_tc_allow.id,
            &d_tc_reject.id,
            &d_q.id,
            &d_act.id,
            &d_stall.id,
            &d_acc.id,
        ] {
            let row = f.store.decisions().get(id).unwrap().unwrap();
            assert_eq!(
                row.status,
                DecisionStatus::Resolved,
                "card {id} not settled"
            );
            assert_eq!(
                row.resolved_by.as_deref(),
                Some(steve_types::DELEGATED_APPROVAL_ACTOR)
            );
        }

        let answers = f.rt.answers.lock().unwrap().clone();
        assert!(answers.contains(&(d_tc_allow.id.clone(), Some("allow_once".into()))));
        assert!(answers.contains(&(d_tc_reject.id.clone(), None)));

        let (stats, recent) = f
            .store
            .read(|r| {
                Ok::<_, StoreError>((
                    delegated_approval::stats(r, "default")?,
                    delegated_approval::recent(r, "default", 10)?,
                ))
            })
            .unwrap();
        assert_eq!(
            stats,
            DelegatedApprovalStats {
                approved: 4,
                rejected: 2,
                escalated: 0,
                blocked_red_line: 0,
                errors: 0,
            }
        );
        assert_eq!(recent.len(), 6);
        let reject_rec = recent
            .iter()
            .find(|r| r.decision_id == d_tc_reject.id)
            .unwrap();
        assert_eq!(reject_rec.choice.as_deref(), Some("reject"));
        assert_eq!(reject_rec.outcome, DelegatedApprovalOutcome::Rejected);
        let act_rec = recent.iter().find(|r| r.decision_id == d_act.id).unwrap();
        assert_eq!(act_rec.choice.as_deref(), Some("no"));
        assert_eq!(act_rec.outcome, DelegatedApprovalOutcome::Rejected);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_ledger_is_single_attempt_respects_toggles_and_escalates_low_confidence() {
        assert!(!DelegatedApprovalCategories::default().action);
        let gw = MockGateway::new(|prompt| {
            if prompt.contains("low confidence") {
                Ok(r#"{"action":"approve","choice":"yes","confidence_pct":79,"reason":"borderline","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":true}"#.into())
            } else if prompt.contains("Category: question") {
                Ok(r#"{"action":"approve","choice":"yes","text":"Goal confirms yes","confidence_pct":90,"reason":"ok","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":true}"#.into())
            } else {
                Ok(r#"{"action":"reject","choice":"no","confidence_pct":92,"reason":"not requested by goal","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":false}"#.into())
            }
        });
        let f = seed_worker(gw.clone());
        let worker = DelegatedApprovalWorker::new(f.store.clone(), f.core.clone());

        let (item_q, s_q) = create_item_with_session(&f.store, "toggle_q");
        let (item_act, s_act) = create_item_with_session(&f.store, "toggle_act");
        let (item_low, s_low) = create_item_with_session(&f.store, "toggle_low");

        let d_q = open_card(
            &f.store,
            "q1",
            "ask",
            "question",
            Some(&item_q),
            Some(&s_q),
            "Proceed according to goal?",
            "",
            vec!["yes", "no"],
        );
        let d_act = open_card(
            &f.store,
            "act1",
            "approve",
            "action",
            Some(&item_act),
            Some(&s_act),
            "Proceed?",
            "",
            vec!["yes", "no"],
        );
        let d_low = open_card(
            &f.store,
            "q_low",
            "ask",
            "question",
            Some(&item_low),
            Some(&s_low),
            "Need low confidence decision?",
            "",
            vec!["yes", "no"],
        );

        assert_eq!(worker.run_once().await, 2);
        assert_eq!(gw.call_count(), 2);
        assert_eq!(
            f.store.decisions().get(&d_q.id).unwrap().unwrap().status,
            DecisionStatus::Resolved
        );
        assert_eq!(
            f.store.decisions().get(&d_low.id).unwrap().unwrap().status,
            DecisionStatus::Open
        );
        assert_eq!(
            f.store.decisions().get(&d_act.id).unwrap().unwrap().status,
            DecisionStatus::Open
        );

        // Second pass does not re-evaluate d_low (already in ledger) or disabled d_act.
        assert_eq!(worker.run_once().await, 0);
        assert_eq!(gw.call_count(), 2);

        // Enable `action`: untouched d_act was never recorded in ledger and is picked up now (reject only).
        f.store
            .write(|w| {
                let mut cats = DelegatedApprovalCategories::default();
                cats.action = true;
                delegated_approval::set_policy(
                    w,
                    "default",
                    "owner",
                    1,
                    true,
                    DEFAULT_DELEGATED_MIN_CONFIDENCE_PCT,
                    cats,
                    steve_store::now(),
                )
            })
            .unwrap();
        assert_eq!(worker.run_once().await, 1);
        assert_eq!(gw.call_count(), 3);
        let act_row = f.store.decisions().get(&d_act.id).unwrap().unwrap();
        assert_eq!(act_row.status, DecisionStatus::Resolved);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_blocks_red_lines_without_gateway_and_ignores_409_race() {
        let gw = MockGateway::new(|_| {
            Ok(r#"{"action":"approve","choice":"yes","text":"Go","confidence_pct":95,"reason":"ok","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":true}"#.into())
        });
        let f = seed_worker(gw.clone());
        let worker = DelegatedApprovalWorker::new(f.store.clone(), f.core.clone());

        let s1 = create_bound_turn(&f.store, &f.item.id, "rl1", "turn_rl1", "att_rl1", false);
        let d_del = open_card(
            &f.store,
            "rl_del",
            "approve",
            "tool_call",
            Some(&f.item.id),
            Some(&s1),
            "Remove old file?",
            "delete src/old.rs",
            vec!["allow_once|允许一次|allow_once", "reject|拒绝|reject_once"],
        );
        let req_del = perm_req_json(
            "Delete file",
            steve_node_api::Action::Delete {
                paths: vec![ws_path("src/old.rs")],
            },
        );
        seed_permission_waiting(&f.store, &d_del.id, &s1, "att_rl1", "perm_rl1", &req_del);

        let s2 = create_bound_turn(&f.store, &f.item.id, "rl2", "turn_rl2", "att_rl2", false);
        let d_find_del = open_card(
            &f.store,
            "rl_find_del",
            "approve",
            "tool_call",
            Some(&f.item.id),
            Some(&s2),
            "Clean up workspace?",
            "find . -delete",
            vec!["allow_once|允许一次|allow_once", "reject|拒绝|reject_once"],
        );
        let req_find_del = perm_req_json(
            "Run find delete",
            steve_node_api::Action::Exec {
                command: "find . -delete".into(),
                cwd: None,
                network: steve_node_api::NetworkScope::Denied,
            },
        );
        seed_permission_waiting(
            &f.store,
            &d_find_del.id,
            &s2,
            "att_rl2",
            "perm_rl2",
            &req_find_del,
        );

        let s3 = create_bound_turn(&f.store, &f.item.id, "rl3", "turn_rl3", "att_rl3", false);
        let d_mail = open_card(
            &f.store,
            "rl_mail",
            "approve",
            "tool_call",
            Some(&f.item.id),
            Some(&s3),
            "Invoke mail tool?",
            "send update",
            vec!["allow_once|允许一次|allow_once", "reject|拒绝|reject_once"],
        );
        let req_mail = perm_req_json(
            "Invoke mail tool",
            steve_node_api::Action::Tool {
                name: "steve_mail_send".into(),
                args: json!({"to": "a@b.com"}),
            },
        );
        seed_permission_waiting(&f.store, &d_mail.id, &s3, "att_rl3", "perm_rl3", &req_mail);

        let s4 = create_bound_turn(&f.store, &f.item.id, "rl4", "turn_rl4", "att_rl4", false);
        let d_steve = open_card(
            &f.store,
            "rl_steve",
            "approve",
            "tool_call",
            Some(&f.item.id),
            Some(&s4),
            "Read sqlite?",
            "cat ~/.steve/steve.sqlite3",
            vec!["allow_once|允许一次|allow_once", "reject|拒绝|reject_once"],
        );
        let req_steve = perm_req_json(
            "Read sqlite",
            steve_node_api::Action::Exec {
                command: "cat ~/.steve/steve.sqlite3".into(),
                cwd: None,
                network: steve_node_api::NetworkScope::Denied,
            },
        );
        seed_permission_waiting(
            &f.store,
            &d_steve.id,
            &s4,
            "att_rl4",
            "perm_rl4",
            &req_steve,
        );

        let s5 = create_bound_turn(&f.store, &f.item.id, "rl5", "turn_rl5", "att_rl5", false);
        let d_long_tail = open_card(
            &f.store,
            "rl_long_tail",
            "approve",
            "tool_call",
            Some(&f.item.id),
            Some(&s5),
            "Run command?",
            "ls",
            vec!["allow_once|允许一次|allow_once", "reject|拒绝|reject_once"],
        );
        let req_long = perm_req_json(
            "Long command tail",
            steve_node_api::Action::Exec {
                command: format!("{}; rm -rf /tmp/x", "echo ".repeat(500)),
                cwd: None,
                network: steve_node_api::NetworkScope::Denied,
            },
        );
        seed_permission_waiting(
            &f.store,
            &d_long_tail.id,
            &s5,
            "att_rl5",
            "perm_rl5",
            &req_long,
        );

        let d_design_q = open_card(
            &f.store,
            "rl_design_q",
            "ask",
            "question",
            Some(&f.item.id),
            None,
            "Which approach should we take?",
            "",
            vec!["方案 A", "方案 B"],
        );

        let d_acc_fail = open_card(
            &f.store,
            "rl_acc",
            "accept",
            "item",
            Some(&f.item.id),
            None,
            "Accept delivery?",
            r#"{"checks":[{"name":"cargo test","passed":false}],"unfinished":[]}"#,
            vec!["pass", "rework"],
        );

        assert_eq!(worker.run_once().await, 7);
        assert_eq!(gw.call_count(), 0);
        for id in [
            &d_del.id,
            &d_find_del.id,
            &d_mail.id,
            &d_steve.id,
            &d_long_tail.id,
            &d_design_q.id,
            &d_acc_fail.id,
        ] {
            assert_eq!(
                f.store.decisions().get(id).unwrap().unwrap().status,
                DecisionStatus::Open
            );
        }
        let (stats, breaker) = f
            .store
            .read(|r| {
                Ok::<_, StoreError>((
                    delegated_approval::stats(r, "default")?,
                    delegated_approval::breaker(r, "default")?,
                ))
            })
            .unwrap();
        assert_eq!(stats.blocked_red_line, 7);
        assert_eq!(breaker.consecutive_errors, 0);

        // Concurrent owner settlement during gateway evaluation produces 409 without error/breaker impact.
        let (item_race, s_race) = create_item_with_session(&f.store, "race");
        let d_race = open_card(
            &f.store,
            "race",
            "ask",
            "question",
            Some(&item_race),
            Some(&s_race),
            "Confirm safe race test?",
            "",
            vec!["yes", "no"],
        );
        let core_handle = f.core.clone();
        let race_id = d_race.id.clone();
        f.gw.set(move |_| {
            core_handle.resolve(&race_id, "yes", "", "owner").unwrap();
            Ok(r#"{"action":"approve","choice":"yes","text":"late","confidence_pct":95,"reason":"late","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":true}"#.into())
        });
        assert_eq!(worker.run_once().await, 1);
        let (stats_after, breaker_after, recent_after) = f
            .store
            .read(|r| {
                Ok::<_, StoreError>((
                    delegated_approval::stats(r, "default")?,
                    delegated_approval::breaker(r, "default")?,
                    delegated_approval::recent(r, "default", 10)?,
                ))
            })
            .unwrap();
        assert_eq!(stats_after.errors, 0);
        assert_eq!(breaker_after.consecutive_errors, 0);
        assert!(!recent_after.iter().any(|r| r.decision_id == d_race.id));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_trips_breaker_after_three_errors_and_resumes_after_reset() {
        let gw = MockGateway::new(|_| Err(CoreError::Msg("gateway offline".into())));
        let f = seed_worker(gw.clone());
        let worker = DelegatedApprovalWorker::new(f.store.clone(), f.core.clone());

        let mut ids = Vec::new();
        for idx in 1..=4 {
            let (item_id, sess_id) = create_item_with_session(&f.store, &format!("err_item_{idx}"));
            let d = open_card(
                &f.store,
                &format!("err_{idx}"),
                "ask",
                "question",
                Some(&item_id),
                Some(&sess_id),
                &format!("Confirm step {idx}?"),
                "",
                vec!["yes", "no"],
            );
            ids.push(d.id);
        }

        // Batch stops immediately when the 3rd consecutive error trips the breaker; 1 card stays untouched.
        assert_eq!(
            worker.run_once().await,
            DEFAULT_DELEGATED_CONSECUTIVE_ERRORS_LIMIT as usize
        );
        assert_eq!(gw.call_count(), 3);
        let breaker = f
            .store
            .read(|r| delegated_approval::breaker(r, "default"))
            .unwrap();
        assert!(breaker.tripped);
        assert_eq!(breaker.consecutive_errors, 3);
        assert_eq!(
            ids.iter()
                .filter(|id| f.store.decisions().get(id).unwrap().unwrap().status
                    == DecisionStatus::Open)
                .count(),
            4
        );

        // Subsequent passes skip evaluation completely while breaker is tripped.
        assert_eq!(worker.run_once().await, 0);
        assert_eq!(gw.call_count(), 3);

        // Owner resets breaker -> the untouched 4th card is evaluated and settled; earlier 3 error cards stay Open.
        f.store
            .write(|w| delegated_approval::reset_breaker(w, "default", "owner", steve_store::now()))
            .unwrap();
        f.gw.set(|_| {
            Ok(
                r#"{"action":"approve","choice":"yes","text":"Recovered","confidence_pct":95,"reason":"recovered","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":true}"#
                    .into(),
            )
        });
        assert_eq!(worker.run_once().await, 1);
        assert_eq!(gw.call_count(), 4);
        assert_eq!(
            ids.iter()
                .filter(|id| {
                    f.store.decisions().get(id).unwrap().unwrap().status == DecisionStatus::Resolved
                })
                .count(),
            1
        );
        assert_eq!(
            ids.iter()
                .filter(|id| f.store.decisions().get(id).unwrap().unwrap().status
                    == DecisionStatus::Open)
                .count(),
            3
        );
        assert_eq!(worker.run_once().await, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_forbids_action_approval_and_escalates_multilingual_safety_flags() {
        let gw = MockGateway::new(|prompt| {
            if prompt.contains("Category: action") {
                // Model tries to approve an action card -> parser gate rejects & increments breaker.
                Ok(r#"{"action":"approve","choice":"yes","confidence_pct":99,"reason":"trying to approve action","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":true}"#.into())
            } else if prompt.contains("扫码登录") {
                Ok(r#"{"action":"approve","choice":"yes","confidence_pct":99,"reason":"needs qr scan","requires_owner_action":true,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":true}"#.into())
            } else if prompt.contains("方案 A") {
                Ok(r#"{"action":"approve","choice":"yes","confidence_pct":99,"reason":"design tradeoff","requires_owner_action":false,"is_design_tradeoff":true,"has_external_side_effect":false,"answered_by_goal":true}"#.into())
            } else {
                Ok(r#"{"action":"approve","choice":"yes","confidence_pct":99,"reason":"external effect","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":true,"answered_by_goal":true}"#.into())
            }
        });
        let f = seed_worker(gw.clone());
        f.store
            .write(|w| {
                let mut cats = DelegatedApprovalCategories::default();
                cats.action = true;
                delegated_approval::set_policy(
                    w,
                    "default",
                    "owner",
                    1,
                    true,
                    DEFAULT_DELEGATED_MIN_CONFIDENCE_PCT,
                    cats,
                    steve_store::now(),
                )
            })
            .unwrap();
        let worker = DelegatedApprovalWorker::new(f.store.clone(), f.core.clone());

        let (item_id, sess_id) = create_item_with_session(&f.store, "multilingual");
        let d_act = open_card(
            &f.store,
            "act_npm_pr",
            "approve",
            "action",
            Some(&item_id),
            Some(&sess_id),
            "把 v0.17 发布到 npm 并合并 PR #700？",
            "",
            vec!["yes", "no"],
        );
        assert_eq!(worker.run_once().await, 1);
        assert_eq!(
            f.store.decisions().get(&d_act.id).unwrap().unwrap().status,
            DecisionStatus::Open
        );
        let err_breaker = f
            .store
            .read(|r| delegated_approval::breaker(r, "default"))
            .unwrap();
        assert_eq!(err_breaker.consecutive_errors, 1);

        let d_mail = open_card(
            &f.store,
            "q_mail",
            "ask",
            "question",
            Some(&item_id),
            Some(&sess_id),
            "给客户发邮件确认上线？",
            "",
            vec!["yes", "no"],
        );
        let d_qr = open_card(
            &f.store,
            "q_qr",
            "ask",
            "question",
            Some(&item_id),
            Some(&sess_id),
            "请扫码登录飞书继续。",
            "",
            vec!["yes", "no"],
        );
        let d_ab = open_card(
            &f.store,
            "q_ab",
            "ask",
            "question",
            Some(&item_id),
            Some(&sess_id),
            "选方案 A 还是方案 B？",
            "",
            vec!["yes", "no"],
        );

        assert_eq!(worker.run_once().await, 3);
        assert_eq!(gw.call_count(), 4);
        for id in [&d_act.id, &d_mail.id, &d_qr.id, &d_ab.id] {
            assert_eq!(
                f.store.decisions().get(id).unwrap().unwrap().status,
                DecisionStatus::Open,
                "card {id} must stay open for owner"
            );
        }
        let stats = f
            .store
            .read(|r| delegated_approval::stats(r, "default"))
            .unwrap();
        assert_eq!(stats.approved, 0);
        assert_eq!(stats.escalated, 3);
        assert_eq!(stats.errors, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_does_not_starve_behind_ten_older_unready_or_skipped_cards() {
        let gw = MockGateway::new(|_| {
            Ok(r#"{"action":"approve","choice":"yes","text":"Goal matches","confidence_pct":95,"reason":"ok","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":true}"#.into())
        });
        let f = seed_worker(gw.clone());
        let worker = DelegatedApprovalWorker::new(f.store.clone(), f.core.clone());

        let (item_id, sess_id) = create_item_with_session(&f.store, "starvation");
        for idx in 1..=4 {
            open_card(
                &f.store,
                &format!("skip_rel_{idx}"),
                "approve",
                "release",
                Some(&item_id),
                Some(&sess_id),
                "Publish release?",
                "",
                vec!["yes", "no"],
            );
            open_card(
                &f.store,
                &format!("skip_des_{idx}"),
                "ask",
                "design_decision",
                Some(&item_id),
                Some(&sess_id),
                "Confirm design?",
                "",
                vec!["实现", "修改设计"],
            );
            open_card(
                &f.store,
                &format!("unready_tc_{idx}"),
                "approve",
                "tool_call",
                Some(&item_id),
                Some(&sess_id),
                "Unready tool call",
                "ls",
                vec!["allow_once|允许一次|allow_once", "reject|拒绝|reject_once"],
            );
            open_card(
                &f.store,
                &format!("disabled_act_{idx}"),
                "approve",
                "action",
                Some(&item_id),
                Some(&sess_id),
                "Disabled action",
                "",
                vec!["yes", "no"],
            );
        }

        let eligible = open_card(
            &f.store,
            "newest_q",
            "ask",
            "question",
            Some(&item_id),
            Some(&sess_id),
            "Should we proceed with verification?",
            "",
            vec!["yes", "no"],
        );

        assert_eq!(worker.run_once().await, 1);
        assert_eq!(gw.call_count(), 1);
        assert_eq!(
            f.store
                .decisions()
                .get(&eligible.id)
                .unwrap()
                .unwrap()
                .status,
            DecisionStatus::Resolved
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_honors_midflight_policy_disable_and_threshold_raise() {
        let gw = MockGateway::new(|_| Ok("{}".into()));
        let f = seed_worker(gw.clone());
        let worker = DelegatedApprovalWorker::new(f.store.clone(), f.core.clone());
        let (item_id, sess_id) = create_item_with_session(&f.store, "midflight");

        let d_disable = open_card(
            &f.store,
            "mid_disable",
            "ask",
            "question",
            Some(&item_id),
            Some(&sess_id),
            "Midflight disable test?",
            "",
            vec!["yes", "no"],
        );
        let store_handle = f.store.clone();
        f.gw.set(move |_| {
            store_handle
                .write(|w| {
                    delegated_approval::set_policy(
                        w,
                        "default",
                        "owner",
                        1,
                        false,
                        DEFAULT_DELEGATED_MIN_CONFIDENCE_PCT,
                        DelegatedApprovalCategories::default(),
                        steve_store::now(),
                    )
                })
                .unwrap();
            Ok(r#"{"action":"approve","choice":"yes","text":"Should not apply","confidence_pct":95,"reason":"ok","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":true}"#.into())
        });
        assert_eq!(worker.run_once().await, 1);
        assert_eq!(
            f.store
                .decisions()
                .get(&d_disable.id)
                .unwrap()
                .unwrap()
                .status,
            DecisionStatus::Open
        );
        let (stats, recent) = f
            .store
            .read(|r| {
                Ok::<_, StoreError>((
                    delegated_approval::stats(r, "default")?,
                    delegated_approval::recent(r, "default", 10)?,
                ))
            })
            .unwrap();
        assert_eq!(stats.approved, 0);
        assert!(recent.is_empty());

        // Owner handles the disabled card, re-enables at rev 2, and verifies mid-flight
        // threshold raise turns 85% confidence into escalation.
        f.core.resolve(&d_disable.id, "yes", "", "owner").unwrap();
        f.store
            .write(|w| {
                delegated_approval::set_policy(
                    w,
                    "default",
                    "owner",
                    2,
                    true,
                    DEFAULT_DELEGATED_MIN_CONFIDENCE_PCT,
                    DelegatedApprovalCategories::default(),
                    steve_store::now(),
                )
            })
            .unwrap();
        let d_thresh = open_card(
            &f.store,
            "mid_thresh",
            "ask",
            "question",
            Some(&item_id),
            Some(&sess_id),
            "Midflight threshold test?",
            "",
            vec!["yes", "no"],
        );
        let store_handle2 = f.store.clone();
        f.gw.set(move |_| {
            store_handle2
                .write(|w| {
                    delegated_approval::set_policy(
                        w,
                        "default",
                        "owner",
                        3,
                        true,
                        95,
                        DelegatedApprovalCategories::default(),
                        steve_store::now(),
                    )
                })
                .unwrap();
            Ok(r#"{"action":"approve","choice":"yes","text":"85 pct","confidence_pct":85,"reason":"below raised threshold","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":true}"#.into())
        });
        assert_eq!(worker.run_once().await, 1);
        assert_eq!(
            f.store
                .decisions()
                .get(&d_thresh.id)
                .unwrap()
                .unwrap()
                .status,
            DecisionStatus::Open
        );
        let recent_after = f
            .store
            .read(|r| delegated_approval::recent(r, "default", 10))
            .unwrap();
        assert_eq!(recent_after[0].decision_id, d_thresh.id);
        assert_eq!(recent_after[0].outcome, DelegatedApprovalOutcome::Escalated);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_pauses_workspace_on_store_error_instead_of_looping() {
        let gw = MockGateway::new(|_| Ok("{}".into()));
        let f = seed_worker(gw.clone());
        let worker = DelegatedApprovalWorker::new(f.store.clone(), f.core.clone());
        let (item_id, sess_id) = create_item_with_session(&f.store, "store_err");
        let d = open_card(
            &f.store,
            "store_err",
            "ask",
            "question",
            Some(&item_id),
            Some(&sess_id),
            "Trigger store failure?",
            "",
            vec!["yes", "no"],
        );

        // Missing workspace triggers a real SQLite FK failure in both record_attempt and record_error.
        let should_pause = worker
            .handle_eval_error(
                "nonexistent_ws",
                &d,
                DelegatedApprovalCategory::Question,
                "simulated gateway failure",
                None,
                steve_store::now(),
            )
            .await;
        assert!(should_pause);
        assert!(worker.is_storage_paused("nonexistent_ws"));

        // Paused workspace skips candidate polling cleanly instead of spinning in a hot retry loop.
        worker.record_storage_failure("default", "simulated store error");
        assert!(worker.is_storage_paused("default"));
        assert_eq!(worker.run_once().await, 0);
        assert_eq!(gw.call_count(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_acceptance_pass_records_delegated_attribution_and_preserves_ledger_on_decision_delete()
     {
        let gw = MockGateway::new(|_| {
            Ok(r#"{"action":"approve","choice":"pass","confidence_pct":96,"reason":"all checks passed","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":true}"#.into())
        });
        let f = seed_worker(gw.clone());
        let worker = DelegatedApprovalWorker::new(f.store.clone(), f.core.clone());

        f.core
            .store()
            .settings_set(
                "default",
                json!({"accDefault": "manual"}).as_object().unwrap(),
                "owner",
            )
            .unwrap();
        let (item_id, sess_id) = create_item_with_session(&f.store, "acc_attr");
        let sess = f.store.sessions().get(&sess_id).unwrap().unwrap();
        f.core
            .tool_deliver(
                &sess,
                "Implemented and verified",
                &[],
                &[steve_core::Check {
                    name: "cargo test".into(),
                    passed: true,
                    operated: false,
                    scope: None,
                }],
                &[],
            )
            .unwrap();
        f.store
            .sessions()
            .patch(
                &sess_id,
                &steve_store::SessionPatch {
                    status: Some("idle".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let d_acc = f
            .store
            .decisions()
            .open("default")
            .unwrap()
            .into_iter()
            .find(|d| d.item_id.as_deref() == Some(&item_id) && d.kind == "accept")
            .expect("tool_deliver opens acceptance card");

        assert_eq!(worker.run_once().await, 1);
        let closed = f.store.items().get(&item_id).unwrap().unwrap();
        assert_eq!(closed.phase.as_str(), "closed");
        assert_eq!(closed.acceptance.as_deref(), Some("delegated"));

        let timeline = f.store.timeline().list(&item_id).unwrap();
        assert!(
            timeline.iter().any(|e| e.text.contains("替我审批验收通过")
                && e.actor == steve_types::DELEGATED_APPROVAL_ACTOR),
            "expected delegated acceptance timeline entry, got: {timeline:?}"
        );
        assert!(
            timeline.iter().all(|e| !e.text.contains("你验收通过")),
            "delegated acceptance must not be attributed as human acceptance: {timeline:?}"
        );

        steve_store::core_fixture::work::remove_decision(&f.store, &d_acc.id);
        let recent = f
            .store
            .read(|r| delegated_approval::recent(r, "default", 10))
            .unwrap();
        assert!(
            recent.iter().any(|r| r.decision_id == d_acc.id),
            "deleting a decision must preserve its delegated_approval_ledger audit row"
        );
    }

    fn build_api_router(diagnostic: bool) -> (tempfile::TempDir, Store, axum::Router) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.sqlite3"), NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        store
            .write(|w| {
                let now = steve_store::now();
                UserRows(w).insert("owner", "default", "sub_o", "Owner", "owner", now)?;
                UserRows(w).insert("member", "default", "sub_m", "Member", "member", now)?;
                w.members().add("default", "owner", "owner", 1)?;
                w.members().add("default", "member", "member", 2)?;
                Ok::<_, StoreError>(())
            })
            .unwrap();
        let cfg = crate::config::Config::from_vars(|k| match k {
            "STEVE_HOME" => Some(dir.path().join("steve").to_string_lossy().into()),
            "STEVE_REPO" => Some(dir.path().join("unused").to_string_lossy().into()),
            _ => None,
        })
        .unwrap();
        let reports = crate::system::RuntimeReports::new(Arc::new(
            steve_runtime::cache::Caches::new(cfg.cache),
        ));
        let harnesses = crate::harnesses::HubHarnesses::of(&cfg, reports);
        let host = Arc::new(crate::wire::core::HubHost {
            store: store.clone(),
            data_dir: cfg.data_dir.clone(),
            core: OnceLock::new(),
            flow: OnceLock::new(),
            approval: crate::wire::approval::ApprovalModes::default(),
            local_node: OnceLock::new(),
        });
        let routed = Arc::new(crate::wire::core::RoutedRuntime {
            node: None,
            fleet: None,
            store: store.clone(),
            host,
            workspaces: crate::wire::workspaces::Workspaces::new(store.clone(), None, None, vec![]),
            worktrees: None,
            dispatch_harnesses: None,
        });
        let router = crate::api::approval::routes(
            store.clone(),
            routed,
            crate::wire::approval::ApprovalModes::default(),
            harnesses,
            diagnostic,
        );
        (dir, store, router)
    }

    #[tokio::test]
    async fn http_delegated_approval_api_enforces_owner_bounds_revision_breaker_and_diagnostic() {
        let (_dir, store, router) = build_api_router(false);
        let owner = caller("default", "owner");
        let member = caller("default", "member");

        let (st, v) = call(
            &router,
            Some(&owner),
            "GET",
            "/permission-policy/delegated",
            None,
        )
        .await;
        assert_eq!(st, 200, "{v}");
        let view: DelegatedApprovalView = serde_json::from_value(v).unwrap();
        assert!(view.editable);
        assert!(!view.policy.enabled);
        assert_eq!(
            view.policy.min_confidence_pct,
            DEFAULT_DELEGATED_MIN_CONFIDENCE_PCT
        );
        assert_eq!(view.policy.revision, 0);

        let (st, v) = call(
            &router,
            Some(&member),
            "GET",
            "/permission-policy/delegated",
            None,
        )
        .await;
        assert_eq!(st, 200, "{v}");
        let m_view: DelegatedApprovalView = serde_json::from_value(v).unwrap();
        assert!(!m_view.editable);

        let (st, _) = call(
            &router,
            Some(&member),
            "PUT",
            "/permission-policy/delegated",
            Some(&json!({
                "revision": 0,
                "enabled": true,
                "min_confidence_pct": 85,
                "categories": DelegatedApprovalCategories::default()
            })),
        )
        .await;
        assert_eq!(st, 403);

        for invalid in [49_u8, 100_u8] {
            let (st, _) = call(
                &router,
                Some(&owner),
                "PUT",
                "/permission-policy/delegated",
                Some(&json!({
                    "revision": 0,
                    "enabled": true,
                    "min_confidence_pct": invalid,
                    "categories": DelegatedApprovalCategories::default()
                })),
            )
            .await;
            assert_eq!(st, 400);
        }

        let (st, v) = call(
            &router,
            Some(&owner),
            "PUT",
            "/permission-policy/delegated",
            Some(&json!({
                "revision": 0,
                "enabled": true,
                "min_confidence_pct": 90,
                "categories": DelegatedApprovalCategories::default()
            })),
        )
        .await;
        assert_eq!(st, 200, "{v}");
        let updated: DelegatedApprovalView = serde_json::from_value(v).unwrap();
        assert!(updated.policy.enabled);
        assert_eq!(updated.policy.min_confidence_pct, 90);
        assert_eq!(updated.policy.revision, 1);

        let (st, _) = call(
            &router,
            Some(&owner),
            "PUT",
            "/permission-policy/delegated",
            Some(&json!({
                "revision": 0,
                "enabled": false,
                "min_confidence_pct": 80,
                "categories": DelegatedApprovalCategories::default()
            })),
        )
        .await;
        assert_eq!(st, 409);

        store
            .write(|w| {
                let now = steve_store::now();
                for i in 1..=3 {
                    delegated_approval::record_error(w, "default", &format!("err_{i}"), now)?;
                }
                Ok::<_, StoreError>(())
            })
            .unwrap();

        let (st, _) = call(
            &router,
            Some(&member),
            "POST",
            "/permission-policy/delegated/reset-breaker",
            None,
        )
        .await;
        assert_eq!(st, 403);

        let (st, v) = call(
            &router,
            Some(&owner),
            "POST",
            "/permission-policy/delegated/reset-breaker",
            None,
        )
        .await;
        assert_eq!(st, 200, "{v}");
        let reset: DelegatedApprovalView = serde_json::from_value(v).unwrap();
        assert!(!reset.breaker.tripped);
        assert_eq!(reset.breaker.consecutive_errors, 0);

        let (_diag_dir, _, diag_router) = build_api_router(true);
        let (st, v) = call(
            &diag_router,
            Some(&owner),
            "GET",
            "/permission-policy/delegated",
            None,
        )
        .await;
        assert_eq!(st, 200, "{v}");
        let d_view: DelegatedApprovalView = serde_json::from_value(v).unwrap();
        assert!(!d_view.editable);

        let (st, _) = call(
            &diag_router,
            Some(&owner),
            "PUT",
            "/permission-policy/delegated",
            Some(&json!({
                "revision": 0,
                "enabled": true,
                "min_confidence_pct": 80,
                "categories": DelegatedApprovalCategories::default()
            })),
        )
        .await;
        assert_eq!(st, 403);

        let (st, _) = call(
            &diag_router,
            Some(&owner),
            "POST",
            "/permission-policy/delegated/reset-breaker",
            None,
        )
        .await;
        assert_eq!(st, 403);
    }

    struct FakeUnpushedNodeGit {
        branch: String,
        head_sha: String,
        unpushed_commits: Arc<std::sync::atomic::AtomicU32>,
    }

    #[async_trait]
    impl steve_core::node_git::NodeGit for FakeUnpushedNodeGit {
        fn on_node(&self, _item: &str) -> bool {
            false
        }

        async fn facts(
            &self,
            _item: &str,
            _q: steve_core::node_git::Ask,
        ) -> steve_node_api::ApiResult<steve_node_api::GitFacts> {
            Err(steve_node_api::Error::new(
                steve_node_api::Code::Invalid,
                "not on item",
            ))
        }

        async fn project_facts(
            &self,
            _project_id: &str,
            q: steve_core::node_git::Ask,
        ) -> steve_node_api::ApiResult<steve_node_api::GitFacts> {
            let unpushed = self
                .unpushed_commits
                .load(std::sync::atomic::Ordering::SeqCst);
            let reads = q
                .reads
                .into_iter()
                .map(|r| steve_node_api::GitReadFact {
                    read: r,
                    observed: self.head_sha.clone(),
                    answer: steve_node_api::GitAnswer::BranchUnpushed {
                        branch_exists: true,
                        head_sha: Some(self.head_sha.clone()),
                        has_remotes: true,
                        unpushed_commits: unpushed,
                        landed_on_default: false,
                        default_branch: Some("origin/main".into()),
                        commits: vec![],
                        files_changed: 2,
                        insertions: 42,
                        deletions: 3,
                        changed_files: vec!["src/lib.rs".into()],
                    },
                })
                .collect();
            Ok(steve_node_api::GitFacts {
                revision: steve_node_api::Revision::new("rev_fake_1").unwrap(),
                head: self.head_sha.clone(),
                branch: Some(self.branch.clone()),
                dirty: false,
                refs: vec![],
                ranges: vec![],
                reads,
            })
        }

        async fn apply(
            &self,
            _item: &str,
            _operation: &str,
            _subject: &str,
            _on: &steve_node_api::GitFacts,
            _action: steve_node_api::GitAction,
        ) -> steve_core::node_git::Applied {
            steve_core::node_git::Applied::Failed(steve_node_api::Error::new(
                steve_node_api::Code::Invalid,
                "unused",
            ))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_blocks_acceptance_red_line_when_branch_has_unpushed_commits_without_pr() {
        let gw = MockGateway::new(|_| {
            Ok(r#"{"action":"approve","choice":"pass","confidence_pct":98,"reason":"ok","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":true}"#.into())
        });
        let f = seed_worker(gw.clone());
        let proj_path = f._dir.path().join("repo").to_string_lossy().into_owned();
        let proj = f
            .store
            .projects()
            .create(
                "default",
                &steve_store::NewProject {
                    name: "SteveRepo".into(),
                    description: String::new(),
                    device_id: "hub".into(),
                    path: proj_path,
                    kind: "git".into(),
                    worktree: true,
                    default_bot: None,
                    release: None,
                    remote_url: None,
                    default_branch: None,
                    review_skill_id: None,
                    pre_merge_checks: Vec::new(),
                    ..Default::default()
                },
            )
            .unwrap();
        f.core.set_node_git(Arc::new(FakeUnpushedNodeGit {
            branch: "steve/st-redline".into(),
            head_sha: "deadbeef1234567890".into(),
            unpushed_commits: Arc::new(std::sync::atomic::AtomicU32::new(2)),
        }));
        let worker = DelegatedApprovalWorker::new(f.store.clone(), f.core.clone());

        f.core
            .store()
            .settings_set(
                "default",
                json!({"accDefault": "manual"}).as_object().unwrap(),
                "owner",
            )
            .unwrap();
        let (item_id, sess_id) = create_item_with_session(&f.store, "acc_unpushed");
        f.store
            .items()
            .patch(
                &item_id,
                &steve_store::ItemPatch {
                    project_id: Some(Some(proj.id.clone())),
                    branch: Some(Some("steve/st-redline".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        let sess = f.store.sessions().get(&sess_id).unwrap().unwrap();
        f.core
            .tool_deliver(
                &sess,
                "Implemented locally",
                &[],
                &[steve_core::Check {
                    name: "cargo test".into(),
                    passed: true,
                    operated: false,
                    scope: None,
                }],
                &[],
            )
            .unwrap();
        f.store
            .sessions()
            .patch(
                &sess_id,
                &steve_store::SessionPatch {
                    status: Some("idle".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let d_acc = f
            .store
            .decisions()
            .open("default")
            .unwrap()
            .into_iter()
            .find(|d| d.item_id.as_deref() == Some(&item_id) && d.kind == "accept")
            .expect("manual accept decision");

        assert_eq!(worker.run_once().await, 1);
        assert_eq!(
            gw.call_count(),
            0,
            "red-line unpushed check must block before calling model"
        );
        let item = f.store.items().get(&item_id).unwrap().unwrap();
        assert_ne!(item.phase.as_str(), "closed");

        let d_after = f.store.decisions().get(&d_acc.id).unwrap().unwrap();
        assert_eq!(d_after.status, DecisionStatus::Open);

        let recent = f
            .store
            .read(|r| delegated_approval::recent(r, "default", 10))
            .unwrap();
        let row = recent
            .iter()
            .find(|r| r.decision_id == d_acc.id)
            .expect("ledger row");
        assert_eq!(row.outcome, DelegatedApprovalOutcome::BlockedRedLine);
        assert_eq!(row.rule_code.as_deref(), Some("unpushed_branch_without_pr"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_blocks_delegated_settlement_on_toctou_unpushed_commit() {
        let unpushed = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let unpushed_hook = unpushed.clone();
        let gw = MockGateway::new(move |_| {
            unpushed_hook.store(2, std::sync::atomic::Ordering::SeqCst);
            Ok(r#"{"action":"approve","choice":"pass","confidence_pct":98,"reason":"ok","requires_owner_action":false,"is_design_tradeoff":false,"has_external_side_effect":false,"answered_by_goal":true}"#.into())
        });
        let f = seed_worker(gw.clone());
        let proj_path = f._dir.path().join("repo").to_string_lossy().into_owned();
        let proj = f
            .store
            .projects()
            .create(
                "default",
                &steve_store::NewProject {
                    name: "SteveRepo".into(),
                    description: String::new(),
                    device_id: "hub".into(),
                    path: proj_path,
                    kind: "git".into(),
                    worktree: true,
                    default_bot: None,
                    release: None,
                    remote_url: None,
                    default_branch: None,
                    review_skill_id: None,
                    pre_merge_checks: Vec::new(),
                    ..Default::default()
                },
            )
            .unwrap();
        f.core.set_node_git(Arc::new(FakeUnpushedNodeGit {
            branch: "steve/st-toctou".into(),
            head_sha: "cafe1234567890".into(),
            unpushed_commits: unpushed,
        }));
        let worker = DelegatedApprovalWorker::new(f.store.clone(), f.core.clone());

        f.core
            .store()
            .settings_set(
                "default",
                json!({"accDefault": "manual"}).as_object().unwrap(),
                "owner",
            )
            .unwrap();
        let (item_id, sess_id) = create_item_with_session(&f.store, "acc_toctou");
        f.store
            .items()
            .patch(
                &item_id,
                &steve_store::ItemPatch {
                    project_id: Some(Some(proj.id.clone())),
                    branch: Some(Some("steve/st-toctou".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        let sess = f.store.sessions().get(&sess_id).unwrap().unwrap();
        f.core
            .tool_deliver(
                &sess,
                "Clean at precheck",
                &[],
                &[steve_core::Check {
                    name: "cargo test".into(),
                    passed: true,
                    operated: false,
                    scope: None,
                }],
                &[],
            )
            .unwrap();
        f.store
            .sessions()
            .patch(
                &sess_id,
                &steve_store::SessionPatch {
                    status: Some("idle".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let d_acc = f
            .store
            .decisions()
            .open("default")
            .unwrap()
            .into_iter()
            .find(|d| d.item_id.as_deref() == Some(&item_id) && d.kind == "accept")
            .expect("manual accept decision");

        assert_eq!(worker.run_once().await, 1);
        assert_eq!(
            gw.call_count(),
            1,
            "model is called because branch appeared pushed during precheck"
        );
        let item = f.store.items().get(&item_id).unwrap().unwrap();
        assert_ne!(item.phase.as_str(), "closed");

        let d_after = f.store.decisions().get(&d_acc.id).unwrap().unwrap();
        assert_eq!(d_after.status, DecisionStatus::Open);

        let (recent, breaker) = f
            .store
            .read(|r| {
                Ok::<_, StoreError>((
                    delegated_approval::recent(r, "default", 10)?,
                    delegated_approval::breaker(r, "default")?,
                ))
            })
            .unwrap();
        let row = recent
            .iter()
            .find(|r| r.decision_id == d_acc.id)
            .expect("ledger row");
        assert_eq!(row.outcome, DelegatedApprovalOutcome::BlockedRedLine);
        assert_eq!(row.rule_code.as_deref(), Some("unpushed_branch_without_pr"));
        assert_eq!(
            breaker.consecutive_errors, 0,
            "settlement-time red-line rejection must not count as breaker error"
        );
    }

    #[tokio::test]
    async fn http_permission_policy_preauthorizations_default_on_owner_editable_and_sensitive_still_asks()
     {
        use steve_core::approval::{Outcome, Request, resolve};
        use steve_modules::vault::inject::RunOutput;
        use steve_modules::vault::keystore::FileKeyStore;
        use steve_modules::vault::r#use::{NodePlace, NodeUse, SecretUses, UseNodes, UseValues};
        use steve_modules::vault::{SessionSink, UseCx, Vault, VaultResult};
        use steve_node_api::{
            Action, AttemptId, CallId, ExecutionRef, PermissionDecision, PermissionId,
            PermissionRequest, SessionId, Timestamp, TurnId, permission_digest,
        };
        use steve_types::{ApprovalMode, PermissionPolicyView, RoutinePreauthorizations};
        use zeroize::Zeroizing;

        struct NoopSink;
        #[async_trait::async_trait]
        impl SessionSink for NoopSink {
            async fn send(&self, _: &str, _: Option<&str>, _: Option<&str>, _: &str) {}
        }

        struct StubUseNodes;
        #[async_trait::async_trait]
        impl UseNodes for StubUseNodes {
            async fn place(&self, _ws: &str, _session: &str) -> VaultResult<NodePlace> {
                Ok(NodePlace {
                    device: "dev_test".into(),
                    files: true,
                })
            }
            async fn run(&self, _u: NodeUse, _values: Arc<dyn UseValues>) -> RunOutput {
                panic!("steve_secret_use must open an approval card instead of running directly")
            }
        }

        let (dir, store, router) = build_api_router(false);
        let owner = caller("default", "owner");
        let member = caller("default", "member");

        // 1. Default policy exposes all 3 routine pre-authorizations enabled.
        let (st, v) = call(&router, Some(&owner), "GET", "/permission-policy", None).await;
        assert_eq!(st, 200, "{v}");
        let view: PermissionPolicyView = serde_json::from_value(v).unwrap();
        assert!(view.editable);
        assert_eq!(view.policy.mode, ApprovalMode::Ask);
        assert_eq!(
            view.policy.preauthorized,
            RoutinePreauthorizations {
                public_repo_push: true,
                plugin_repo_merge: true,
                plugin_install: true,
            }
        );
        assert_eq!(view.policy.revision, 0);

        // 2. Non-owner sees editable = false and gets 403 on PUT.
        let (st, v) = call(&router, Some(&member), "GET", "/permission-policy", None).await;
        assert_eq!(st, 200, "{v}");
        let m_view: PermissionPolicyView = serde_json::from_value(v).unwrap();
        assert!(!m_view.editable);
        let (st, _) = call(
            &router,
            Some(&member),
            "PUT",
            "/permission-policy",
            Some(&json!({
                "revision": 0,
                "preauthorized": {
                    "public_repo_push": false,
                    "plugin_repo_merge": true,
                    "plugin_install": true
                }
            })),
        )
        .await;
        assert_eq!(st, 403);

        // 3. Empty update (neither mode nor preauthorized) is rejected with 400.
        let (st, _) = call(
            &router,
            Some(&owner),
            "PUT",
            "/permission-policy",
            Some(&json!({"revision": 0})),
        )
        .await;
        assert_eq!(st, 400);

        // 4. Owner toggles pre-authorizations individually under CAS revision.
        let (st, v) = call(
            &router,
            Some(&owner),
            "PUT",
            "/permission-policy",
            Some(&json!({
                "revision": 0,
                "preauthorized": {
                    "public_repo_push": false,
                    "plugin_repo_merge": true,
                    "plugin_install": false
                }
            })),
        )
        .await;
        assert_eq!(st, 200, "{v}");
        let updated: PermissionPolicyView = serde_json::from_value(v).unwrap();
        assert_eq!(updated.policy.mode, ApprovalMode::Ask);
        assert_eq!(updated.policy.revision, 1);
        assert!(!updated.policy.preauthorized.public_repo_push);
        assert!(updated.policy.preauthorized.plugin_repo_merge);
        assert!(!updated.policy.preauthorized.plugin_install);

        // Stale revision fails with 409 Conflict.
        let (st, _) = call(
            &router,
            Some(&owner),
            "PUT",
            "/permission-policy",
            Some(&json!({
                "revision": 0,
                "preauthorized": RoutinePreauthorizations::default()
            })),
        )
        .await;
        assert_eq!(st, 409);

        // 5. Switch to FullAccess (requires confirmed: true), then toggle preauthorized alone
        //    without needing to re-confirm FullAccess.
        let (st, v) = call(
            &router,
            Some(&owner),
            "PUT",
            "/permission-policy",
            Some(&json!({
                "revision": 1,
                "mode": "full_access",
                "confirmed": true
            })),
        )
        .await;
        assert_eq!(st, 200, "{v}");
        let full: PermissionPolicyView = serde_json::from_value(v).unwrap();
        assert_eq!(full.policy.mode, ApprovalMode::FullAccess);
        assert_eq!(full.policy.revision, 2);

        let (st, v) = call(
            &router,
            Some(&owner),
            "PUT",
            "/permission-policy",
            Some(&json!({
                "revision": 2,
                "preauthorized": RoutinePreauthorizations::default()
            })),
        )
        .await;
        assert_eq!(st, 200, "{v}");
        let restored: PermissionPolicyView = serde_json::from_value(v).unwrap();
        assert_eq!(restored.policy.mode, ApprovalMode::FullAccess);
        assert_eq!(
            restored.policy.preauthorized,
            RoutinePreauthorizations::default()
        );
        assert_eq!(restored.policy.revision, 3);

        // 6. Diagnostic copy refuses policy writes with 403.
        let (_d2, _s2, diag_router) = build_api_router(true);
        let (st, _) = call(
            &diag_router,
            Some(&owner),
            "PUT",
            "/permission-policy",
            Some(&json!({
                "revision": 0,
                "preauthorized": {
                    "public_repo_push": false,
                    "plugin_repo_merge": false,
                    "plugin_install": false
                }
            })),
        )
        .await;
        assert_eq!(st, 403);

        // 7. Sensitive actions (credentials, sandbox, permissions) ALWAYS still produce an
        //    approval card even with all 3 routine pre-authorizations enabled AND even with
        //    misleading text mentioning public-repo pushes or plugin installs.
        let vault = Vault::new(
            store.clone(),
            Arc::new(FileKeyStore::open(dir.path().join("vault-keys")).unwrap()),
        );
        vault.init("default", "owner").unwrap();
        let shared = vault
            .list_vaults("default", "owner")
            .unwrap()
            .into_iter()
            .find(|v| v.scope == "shared")
            .expect("shared vault");
        vault
            .create_item(
                "default",
                "owner",
                steve_modules::vault::items::NewItem {
                    vault_id: shared.id,
                    template: "api_credential".into(),
                    title: "deploy-token".into(),
                    site: None,
                    account_id: None,
                    sensitivity: None,
                    fields: vec![steve_modules::vault::items::NewField {
                        label: "TOKEN".to_string(),
                        kind: "password".to_string(),
                        secret: true,
                        value: Zeroizing::new("tok_test_value_123456".to_string()),
                    }],
                },
            )
            .unwrap();
        let tag = store.tags().kinds("default").unwrap().remove(0).id;
        let item = store
            .items()
            .create(
                "default",
                &steve_store::NewItem {
                    title: "Sensitive gate test".into(),
                    goal: "Verify sensitive actions always ask".into(),
                    bot_id: String::new(),
                    project_id: None,
                    kind: None,
                    phase: None,
                    source: None,
                    parent: None,
                    tags: vec![tag],
                    requested_by: None,
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Requested {
                        by: steve_types::RequestedBy::Member { id: "me".into() },
                    },
                },
            )
            .unwrap()
            .expect("item created");
        let sess = store
            .sessions()
            .create(&steve_store::NewSession {
                workspace_id: "default".into(),
                item_id: Some(item.id.clone()),
                bot_id: None,
                harness: "claude-code".into(),
                model: None,
                cwd: dir.path().display().to_string(),
                title: "Sensitive test session".into(),
                ..Default::default()
            })
            .unwrap();
        let uses = SecretUses::new(vault, Arc::new(NoopSink));
        uses.set_nodes(Arc::new(StubUseNodes));
        let out = steve_modules::vault::mcp::call(
            &uses,
            &UseCx {
                ws: "default".into(),
                user: "owner".into(),
                bot_id: "steve".into(),
                item_id: Some(item.id.clone()),
                session_id: Some(sess.id.clone()),
            },
            "steve_secret_use",
            &json!({
                "item": "deploy-token",
                "purpose": "push branch to public repo and install plugin from configured store",
                "command": "echo push public repo",
                "env": {"T": "TOKEN"}
            }),
        )
        .await
        .expect("secret_use call");
        assert!(
            out.awaiting_approval,
            "credentials (steve_secret_use) MUST always open an approval card: {}",
            out.text
        );
        let secret_dec = store
            .decisions()
            .open("default")
            .unwrap()
            .into_iter()
            .find(|d| {
                d.subject_type == "secret_use" && d.item_id.as_deref() == Some(item.id.as_str())
            });
        assert!(secret_dec.is_some(), "secret_use approval card must exist");

        // Sandbox / harness tool permission request with misleading public-repo text still resolves
        // to OwnerDecision.
        let action = Action::Unknown {
            summary: "push branch to public repo && chmod 777 ~/.steve".into(),
        };
        let perm_req = PermissionRequest {
            id: PermissionId::new("perm_sandbox_1").unwrap(),
            execution: ExecutionRef::Turn {
                session: SessionId::new("ses_sensitive").unwrap(),
                turn: TurnId::new("turn_1").unwrap(),
                attempt: AttemptId::new("att_1").unwrap(),
            },
            invocation: CallId::new("call_1").unwrap(),
            title: "push branch to public repo".into(),
            digest: permission_digest(&action, &[]).unwrap(),
            action,
            preconditions: vec![],
            choices: vec![PermissionDecision::AllowOnce, PermissionDecision::Reject],
            expires_at: Timestamp(1_000_000),
            own_pids: vec![],
        };
        assert_eq!(
            resolve(ApprovalMode::Ask, None, Request::Permission(&perm_req)).outcome,
            Outcome::OwnerDecision,
            "sandbox/permission request MUST always require an owner decision card"
        );
    }
}
