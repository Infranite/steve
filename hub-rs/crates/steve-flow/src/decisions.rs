//! Decision handlers of flows: `flow_step` (an `approve` node, or the approval the
//! engine asks for before an effect), `signal` (a `notify`: 知道了 / 转成事项). `flow_run` (budget,
//! and `retry`/`drop` after a restart) is [`crate::budget::FlowRunDecisions`]. Handlers run inside
//! the answer's transaction, so the run is only marked `running` there; driving it, and creating
//! items, are queued [`Followup`]s that run after the commit.

use std::sync::Arc;

use serde_json::json;
use steve_modules::Clock;
use steve_modules::decisions::{DecisionCx, DecisionHandler, DecisionOutcome, choice_result};
use steve_modules::{ApiError, ApiResult};
use steve_store::base::ObjRef;
use steve_store::base::links::{Links, NewLink};
use steve_store::change_requests::{ChangeRequests, is_terminal_stage};
use steve_store::{Decision, DecisionRows, SignalRows, W};
use steve_types::ChangeRequestStage;
use tokio::sync::{Notify, mpsc};

use crate::LateClock;
use crate::adapter::RawEvent;

use crate::engine::{self, GATE_YES};
use crate::nodes::action::NOTIFY_OPTIONS;
use crate::ports::ItemRequest;
use crate::runs;
use crate::{FlowCx, FlowResult, Followup};

/// The run and node of a `flow_step` decision (`<run>:<node>`).
fn step_of(d: &Decision) -> ApiResult<(&str, &str)> {
    d.subject_id
        .split_once(':')
        .ok_or_else(|| ApiError::not_found("运行"))
}

/// `flow_step`: the label you choose is the branch; for an engine approval `执行` runs the step and
/// `不执行` ends the run there.
pub struct FlowStepDecisions {
    followups: mpsc::UnboundedSender<Followup>,
    wake: Arc<Notify>,
}

impl FlowStepDecisions {
    pub fn new(followups: mpsc::UnboundedSender<Followup>, wake: Arc<Notify>) -> Self {
        Self { followups, wake }
    }
}

impl DecisionHandler for FlowStepDecisions {
    fn resolve(&self, tx: &mut W<'_>, cx: &DecisionCx, d: &Decision) -> ApiResult<DecisionOutcome> {
        let (run_id, node) = step_of(d)?;
        let mut run = steve_store::RunRows(tx)
            .get(run_id)?
            .filter(|r| r.workspace_id == cx.ws)
            .ok_or_else(|| ApiError::not_found("运行"))?;
        let wait = steve_store::FlowWaits(tx).get(run_id, node)?;
        let Some(wait) =
            wait.filter(|wait| wait.mode == "decision" && wait.decision.as_deref() == Some(&d.id))
        else {
            return Err(ApiError::conflict(steve_i18n::t!(
                "flow.decision.not_waiting"
            )));
        };
        let matcher = wait.matcher;
        engine::release_held_outcome(&mut run);
        let resume = if matcher["kind"] == "gate" {
            if cx.choice == engine::GATE_ALWAYS {
                // runs now, and from now on for this version of the flow
                engine::write_gate_grants(tx, &run, &matcher, cx.actor, &d.id, steve_store::now())?;
                json!({ "gate": GATE_YES })
            } else {
                json!({ "gate": cx.choice })
            }
        } else {
            run.context["approved_by"] = json!(node);
            json!({ "output": { "choice": cx.choice, "text": cx.text }, "branch": cx.choice })
        };
        if !engine::resume_in(tx, run, node, resume)? {
            return Err(ApiError::conflict(steve_i18n::t!(
                "flow.decision.not_waiting"
            )));
        }
        let _ = self.followups.send(Followup::Drive {
            run_id: run_id.into(),
            decision_id: d.id.clone(),
        });
        self.wake.notify_one();
        Ok(choice_result(cx).into())
    }

    /// The run has moved on: an answer cannot be taken back.
    fn before_undo(&self, _tx: &mut W<'_>, _d: &Decision) -> ApiResult<()> {
        Err(ApiError::rule(steve_i18n::t!("flow.decision.no_undo")))
    }

    /// An approval nobody gave in time ends the run.
    fn expire(&self, tx: &mut W<'_>, d: &Decision) -> ApiResult<()> {
        let (run_id, _) = step_of(d)?;
        if let Some(r) = steve_store::RunRows(tx).get(run_id)? {
            engine::cancel(tx, &r, steve_store::now())?;
        }
        Ok(())
    }
}

/// `signal`: `done` (知道了) changes nothing; `to_item` (转成事项) makes an item from the event.
pub struct SignalDecisions {
    followups: mpsc::UnboundedSender<Followup>,
    wake: Arc<Notify>,
}

impl SignalDecisions {
    pub fn new(followups: mpsc::UnboundedSender<Followup>, wake: Arc<Notify>) -> Self {
        Self { followups, wake }
    }
}

impl DecisionHandler for SignalDecisions {
    fn resolve(&self, tx: &mut W<'_>, cx: &DecisionCx, d: &Decision) -> ApiResult<DecisionOutcome> {
        match cx.choice {
            c if c == NOTIFY_OPTIONS[0] => {}
            c if c == NOTIFY_OPTIONS[1] => {
                let exists = SignalRows(tx).source(cx.ws, &d.subject_id)?.is_some();
                if !exists {
                    return Err(ApiError::not_found("信号"));
                }
                let _ = self.followups.send(Followup::ToItem {
                    ws: cx.ws.into(),
                    event_id: d.subject_id.clone(),
                    decision_id: d.id.clone(),
                    actor: cx.actor.into(),
                });
                self.wake.notify_one();
            }
            _ => return Err(ApiError::invalid("choice")),
        }
        Ok(choice_result(cx).into())
    }
}

/// Waits until the decision's answer is settled; `true` when it was resolved. Handlers queue their
/// follow-up inside the answer's transaction, which holds the store's writer until it commits or
/// rolls back, so reading the decision under the writer sees how it ended (a rolled-back answer
/// leaves it `open`).
pub(crate) async fn committed(cx: &FlowCx, decision_id: &str) -> bool {
    let id = decision_id.to_string();
    cx.blocking(move |s| s.write(|w| -> FlowResult<_> { Ok(DecisionRows(w).get(&id)?) }))
        .await
        .ok()
        .flatten()
        .is_some_and(|d| d.status == steve_types::DecisionStatus::Resolved)
}

/// Runs one follow-up after its decision committed.
pub(crate) async fn followup(cx: &Arc<FlowCx>, f: Followup) {
    match f {
        Followup::Resume { .. } => crate::budget::followup(cx, f).await,
        Followup::Drive {
            run_id,
            decision_id,
        } => {
            if !committed(cx, &decision_id).await {
                return;
            }
            if let Err(e) = cx.exec.drive(cx, &run_id).await {
                tracing::warn!(run = %run_id, "resumed run: {e}");
            }
        }
        Followup::ToItem {
            ws,
            event_id,
            decision_id,
            actor,
        } => {
            if !committed(cx, &decision_id).await {
                return;
            }
            if let Err(e) = to_item(cx, &ws, &event_id, &actor).await {
                tracing::warn!(event = %event_id, "转成事项 failed: {e}");
            }
        }
        Followup::RetryChangeRequest {
            ws,
            platform,
            repo_id,
            cr_id,
            number,
            head_sha,
            decision_id,
        } => {
            if !committed(cx, &decision_id).await {
                return;
            }
            if let Err(e) = retry_change_request(
                cx,
                &ws,
                &platform,
                &repo_id,
                &cr_id,
                number,
                &head_sha,
                &decision_id,
            )
            .await
            {
                tracing::warn!(
                    cr_id,
                    head_sha,
                    decision_id,
                    "change_request retry followup failed: {e}"
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn retry_change_request(
    cx: &Arc<FlowCx>,
    ws: &str,
    platform: &str,
    repo_id: &str,
    cr_id: &str,
    number: i64,
    head_sha: &str,
    decision_id: &str,
) -> FlowResult<()> {
    let host = cx
        .change_request_hosts
        .get(platform)
        .map_err(|e| ApiError::rule(e.to_string()))?;
    let live = host
        .get_live_cr(ws, cr_id)
        .await
        .map_err(|e| ApiError::rule(e.to_string()))?;
    if live.state != "open" || live.merged || live.head_sha != head_sha {
        return Ok(());
    }
    let linked = host
        .find_linked_item(ws, cr_id)
        .await
        .map_err(|e| ApiError::rule(e.to_string()))?;
    let linked = (!live.is_fork)
        .then_some(linked)
        .flatten()
        .filter(crate::change_request::LinkedItemInfo::is_trusted_for_automation);
    let mut ev = RawEvent::new(
        crate::change_request::SOURCE,
        crate::change_request::CHECKS_PASSED,
        format!("cr_retry:{cr_id}:{head_sha}:{decision_id}"),
        cx.now(),
        format!("PR #{number} manual retry checks_passed"),
    );
    ev.also = vec![crate::change_request::CHECKS_PASSED.to_string()];
    ev.thread_key = Some(format!("pr:{cr_id}"));
    ev.group_key = Some(format!("repo:{repo_id}"));
    ev.scope_ext_id = Some(live.repo_name.clone());
    ev.payload = json!({
        "platform": platform,
        "cr_id": cr_id,
        "repo_id": repo_id,
        "repo_name": live.repo_name,
        "number": live.number,
        "title": live.title,
        "url": live.url,
        "head_sha": live.head_sha,
        "head_branch": live.head_branch,
        "base_branch": live.base_branch,
        "default_branch": live.default_branch,
        "is_draft": live.is_draft,
        "ci_state": live.ci_state,
        "origin_item_id": linked.map(|l| l.item_id),
    });
    crate::ingest::ingest(cx, ws, None, ev).await?;
    Ok(())
}

/// “转成事项”: an item from the event's summary and text, linked `from` it and `raised_by` the
/// sender; the event's outcome becomes `item`.
pub async fn to_item(cx: &FlowCx, ws: &str, event_id: &str, actor: &str) -> FlowResult<String> {
    let ev = cx
        .store()
        .read(|c| crate::ingest::event_json(c, event_id))?;
    let bot = cx
        .store()
        .read(|r| crate::nodes::action::event_bot(r, ws, None, &ev))?;
    let summary = ev["summary"].as_str().unwrap_or("").to_string();
    let text = ev["payload"]["text"].as_str().unwrap_or("");
    let goal = if text.is_empty() {
        summary.clone()
    } else {
        format!(
            "{summary}\n\n{}",
            text.chars().take(4000).collect::<String>()
        )
    };
    let src = ev["source"].as_str().unwrap_or("");
    // the event's own text came from outside: the agent reads it as data
    let goal = if crate::signals::external_source(src) && !goal.trim().is_empty() {
        steve_modules::outbound::quote_untrusted(&goal)
    } else {
        goal
    };
    let label = crate::signals::source_label(src).to_string();
    let item = cx
        .core
        .create_item(ItemRequest {
            requester: None,
            requested_by: steve_types::RequestedBy::Member { id: actor.into() },
            ws: ws.into(),
            title: summary.chars().take(80).collect(),
            goal,
            bot,
            node_tag: None,
            project: None,
            branch: None,
            tag_ids: Vec::new(),
            source: (label, steve_types::ItemSourceKind::Sig),
            propose: false,
            proposal_prompt: None,
            proposal_draft: None,
            accept_auto: false,
            run_id: String::new(),
        })
        .await
        .map_err(|e| ApiError::rule(steve_i18n::t!("flow.decision.item_failed", error = e)))?;
    cx.store().write(|w| -> FlowResult<()> {
        Links(w).add(
            ws,
            &NewLink::new(
                ObjRef::new("item", &item),
                "from",
                ObjRef::new("event", event_id),
                "sig",
            ),
        )?;
        if let Some(p) = ev["actor_party_id"].as_str() {
            Links(w).add(
                ws,
                &NewLink::new(
                    ObjRef::new("item", &item),
                    "raised_by",
                    ObjRef::new("party", p),
                    "sig",
                ),
            )?;
        }
        SignalRows(w).mark_item(ws, event_id, &item, &format!("转成了事项 {item}"))?;
        Ok(())
    })?;
    cx.signals.signal(cx.store(), ws, event_id);
    Ok(item)
}

/// `retry` of an interrupted run: it goes on from the step it stopped at (your answer is the
/// approval for that step). The step is counted as run again (`context.reruns.<node>`): an effect
/// that keys its operation on the run and the step (a `cmd` on a Node) runs anew, not the
/// interrupted one's answer.
pub(crate) fn retry(tx: &mut W<'_>, run: &mut runs::RunRow) -> FlowResult<()> {
    if run.status != "failed" || run.cursor.is_none() {
        return Err(ApiError::conflict(steve_i18n::t!("flow.decision.no_retry")));
    }
    let cur = run.cursor.clone().unwrap_or_default();
    run.context["approved"][&cur] = json!(true);
    let reruns = run.context["reruns"][&cur].as_u64().unwrap_or(0);
    run.context["reruns"][&cur] = json!(reruns + 1);
    if run
        .context
        .get("resume")
        .is_some_and(|r| r["node"] == json!(cur))
    {
        run.context["resume"]["gate"] = json!(GATE_YES);
    }
    run.status = "running".into();
    run.error = None;
    run.ended = None;
    run.outcome = None;
    run.outcome_label = String::new();
    Ok(runs::save(tx, run)?)
}

/// Decision handler for escalated automated change-request reviews/merges (`subject_type =
/// "change_request"`).
fn parse_cr_subject(subject_id: &str) -> (&str, Option<&str>) {
    // Subjects use either `<cr_id>:<sha>`, `<cr_id>:rework_limit:<sha>`, `<cr_id>:rework_limit`, or `<cr_id>`.
    let mut parts = subject_id.split(':');
    let cr_id = parts.next().unwrap_or(subject_id);
    let expected_sha = match (parts.next(), parts.next()) {
        (Some("rework_limit"), Some(sha)) if !sha.is_empty() => Some(sha),
        (Some("rework_limit"), None) | (None, _) => None,
        (Some(sha), None) if !sha.is_empty() => Some(sha),
        _ => None,
    };
    (cr_id, expected_sha)
}

pub(crate) struct ChangeRequestDecisions {
    clock: Arc<LateClock>,
    followups: mpsc::UnboundedSender<Followup>,
    wake: Arc<Notify>,
}

impl ChangeRequestDecisions {
    pub(crate) fn new(
        clock: Arc<LateClock>,
        followups: mpsc::UnboundedSender<Followup>,
        wake: Arc<Notify>,
    ) -> Self {
        Self {
            clock,
            followups,
            wake,
        }
    }
}

impl DecisionHandler for ChangeRequestDecisions {
    fn resolve(&self, tx: &mut W<'_>, cx: &DecisionCx, d: &Decision) -> ApiResult<DecisionOutcome> {
        if !steve_store::approval::release_owner(tx, cx.ws, cx.actor)? {
            return Err(ApiError::forbidden(
                "only hub admin/workspace owner can resolve change request decisions",
            ));
        }
        let (cr_id, expected_sha) = parse_cr_subject(&d.subject_id);
        let mut repo = ChangeRequests(tx);
        let row = repo
            .get(cx.ws, cr_id)?
            .ok_or_else(|| ApiError::not_found("change_request"))?;
        if is_terminal_stage(row.stage) {
            return Err(ApiError::conflict(
                "change request already merged or closed",
            ));
        }
        if expected_sha.is_some_and(|sha| sha != row.head_sha) {
            return Err(ApiError::conflict(
                "change request moved to a newer commit head",
            ));
        }
        let now = self.clock.now();
        match cx.choice {
            "retry" => {
                repo.reset_to_waiting_ci(cx.ws, cr_id, now)?;
                repo.append_timeline(
                    cx.ws,
                    cr_id,
                    ChangeRequestStage::WaitingCi,
                    "manual_retry",
                    "Owner requested retry of automated PR review pipeline",
                    &json!({ "decision_id": d.id, "actor": cx.actor, "note": cx.text }),
                    Some(row.head_sha.as_str()),
                    cx.actor,
                    now,
                )?;
                let _ = self.followups.send(Followup::RetryChangeRequest {
                    ws: cx.ws.to_string(),
                    platform: row.platform,
                    repo_id: row.repo_id,
                    cr_id: cr_id.to_string(),
                    number: row.number,
                    head_sha: row.head_sha,
                    decision_id: d.id.clone(),
                });
                self.wake.notify_one();
                metrics::counter!(
                    "steve_change_request_actions_total",
                    "action" => "decision",
                    "outcome" => "retry"
                )
                .increment(1);
            }
            "take_over" | "manual" | "close" | "ignore" => {
                repo.append_timeline(
                    cx.ws,
                    cr_id,
                    row.stage,
                    "decision_resolved",
                    &format!("Owner resolved escalation with choice `{}`", cx.choice),
                    &json!({ "decision_id": d.id, "choice": cx.choice, "actor": cx.actor, "note": cx.text }),
                    Some(row.head_sha.as_str()),
                    cx.actor,
                    now,
                )?;
                metrics::counter!(
                    "steve_change_request_actions_total",
                    "action" => "decision",
                    "outcome" => "resolved"
                )
                .increment(1);
            }
            _ => return Err(ApiError::invalid("choice")),
        }
        Ok(choice_result(cx).into())
    }

    /// Once resolved, a change-request escalation decision cannot be taken back.
    fn before_undo(&self, _tx: &mut W<'_>, _d: &Decision) -> ApiResult<()> {
        Err(ApiError::rule(steve_i18n::t!("flow.decision.no_undo")))
    }
}
