//! The run engine: [`GraphEngine`] walks a run's graph node by node.
//!
//! - After every node, one transaction writes the step (`flow_run_steps`) and moves `cursor` and
//!   `context` on; only then does the next node run, so a restarted Hub continues from `cursor`
//!   ([`recover`]).
//! - A waiting node (`wait`, `approve`, a gated effect, a waiting sub-flow) writes `flow_waits` and
//!   parks the run. Whatever wakes it (a decision, an event, the scheduler's clock, the end of a
//!   child run) stores `context.resume = {node, output, branch | gate | error}` and sets the run
//!   `running` again; the engine then finishes that node from the stored result.
//! - Effectful nodes (sending, paying, changing other systems) run only after an `approve` node on
//!   this run's path, with a grant (`grants`, `subject_type='flow'`), or after an approval the engine
//!   asks for itself (an `approve` decision about the step). Restarts never replay them; dry runs
//!   skip them.
//! - Dry runs (`dry_run=1`) choose `approve` and `bot` branches by `prefer`, pass `wait` at once,
//!   write nothing outside their own run rows and never touch the event's triage result.
//! - After a run stops (ends or waits) the event's result is settled ([`crate::signals::settle`]),
//!   and a finished child run resumes its parent.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Value, json};
use steve_modules::ApiError;
use steve_store::{
    DecisionRows, FlowGrant, FlowRows, FlowWaits, GrantRows, NewDecision, RunRows, W,
};

use crate::exec::{MAX_RETRIES, RETRY_AFTER_MS, RunExecutor, RunStatus};
use crate::graph::{Graph, OnFail};
use crate::nodes::approve::SUBJECT as STEP_SUBJECT;
use crate::nodes::{
    BlockedOutcome, DRY_EFFECT, NodeOutcome, RunCx, WaitSpec, flow::MAX_DEPTH, skipped, wait,
};
use crate::runs::{NewRun, NewStep, RunRow};
use crate::{FlowCx, FlowError, FlowResult, flows, signals};

mod execution;
mod step_write;

/// The executor for every flow, schedules included.
#[derive(Debug, Default, Clone, Copy)]
pub struct GraphEngine;

/// Steps one drive goes at most (graphs are acyclic and ≤ 60 nodes; this only guards bugs).
pub const MAX_STEPS: usize = 200;
/// A dry run is stopped after this long.
pub const DRY_RUN_LIMIT: Duration = Duration::from_secs(30);
/// Error of a run interrupted at an effectful node.
pub const INTERRUPTED: &str = crate::scheduler::INTERRUPTED;
/// The options of the approval the engine asks for before an ungated effect.
pub const GATE_YES: &str = "执行";
pub const GATE_NO: &str = "不执行";
/// The third option, offered when the step has a grant ([`crate::nodes::NodeKind::grant`]): runs
/// it now and writes the grant, bound to the run's flow version (an edit of the flow ends it).
pub const GATE_ALWAYS: &str = "此流程当前版本以后都执行";
/// `grants.until` of a flow grant: it ends with the version, not with time.
pub const FLOW_GRANT_UNTIL: i64 = 253_402_300_799_000;
/// `retry` / `drop` of the `fail` decision about an interrupted run.
pub const RETRY: &str = "retry";
pub const DROP: &str = "drop";

type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[async_trait]
impl RunExecutor for GraphEngine {
    async fn drive(&self, cx: &FlowCx, run_id: &str) -> Result<RunStatus, FlowError> {
        drive(cx, run_id).await
    }

    async fn resume_event(
        &self,
        cx: &FlowCx,
        run_id: &str,
        node_id: &str,
        event_id: &str,
    ) -> Result<RunStatus, FlowError> {
        let event = cx
            .store()
            .read(|c| crate::ingest::event_json(c, event_id))?;
        let woke = cx
            .store()
            .write(|w| wake_event_in(w, run_id, node_id, &event))?;
        if !woke {
            return Ok(RunStatus::Waiting);
        }
        drive(cx, run_id).await
    }

    fn wake_in(
        &self,
        w: &mut W<'_>,
        run_id: &str,
        node_id: &str,
        event: &Value,
    ) -> Result<Option<bool>, FlowError> {
        wake_event_in(w, run_id, node_id, event).map(Some)
    }
}

/// The waiting run `run_id` resumed at its `wait(event)` node `node_id` by `event` when its `when`
/// holds: `running` again with the event as the node's output. `false` = not woken.
fn wake_event_in(w: &mut W<'_>, run_id: &str, node_id: &str, event: &Value) -> FlowResult<bool> {
    let Some(wait) = FlowWaits(w).get(run_id, node_id)? else {
        return Ok(false);
    };
    if wait.mode != "event" {
        return Ok(false);
    }
    let Some(run) = RunRows(w).get(run_id)?.filter(|r| r.status == "waiting") else {
        return Ok(false);
    };
    if let Some(when) = wait.matcher["when"]
        .as_str()
        .filter(|w| !w.trim().is_empty())
    {
        let input = run.context.get("input").cloned().unwrap_or(Value::Null);
        let steps = run.context.get("steps").cloned().unwrap_or(Value::Null);
        let scope = crate::expr::Scope {
            event: Some(event),
            steps: Some(&steps),
            sender: None,
            input: Some(&input),
        };
        if !crate::expr::eval(when, &scope) {
            return Ok(false);
        }
    }
    resume_in(w, run, node_id, json!({ "output": event }))
}

tokio::task_local! { static IN_FLOW: bool; }

tokio::task_local! {
    /// Held by each step's write, inside its blocking task, so a driver that stops waiting (a dry
    /// run's time limit) can wait for the write it left behind before it ends the run.
    static STEP_WRITES: Arc<tokio::sync::Mutex<()>>;
}

/// Drives a run, then settles its event and resumes its parent when it finished.
pub fn drive<'a>(cx: &'a FlowCx, run_id: &'a str) -> BoxFut<'a, FlowResult<RunStatus>> {
    Box::pin(async move {
        let work = async {
            let result = drive_inner(cx, run_id).await;
            after(cx, run_id).await;
            result
        };
        if IN_FLOW.try_with(|v| *v).unwrap_or(false) {
            return work.await;
        }
        let _activity = cx.store().activity("flow").await;
        cx.store().admitted(IN_FLOW.scope(true, work)).await
    })
}

/// After a drive: settle the event (real runs), resume a waiting parent (finished child runs).
async fn after(cx: &FlowCx, run_id: &str) {
    let Ok(Some(run)) = cx.store().read(|r| steve_store::RunRows(r).get(run_id)) else {
        return;
    };
    settle_run_event(cx, run_id, &run);
    resume_waiting_parent(cx, &run).await;
}

/// Reconcile the real event before a parent can observe its child's result.
fn settle_run_event(cx: &FlowCx, run_id: &str, run: &RunRow) {
    if !run.dry_run
        && let Some(evt) = &run.event_id
    {
        match cx.store().write(|tx| signals::settle(tx, evt)) {
            Ok(Some(ws)) => cx.signals.signal(cx.store(), &ws, evt),
            Ok(None) => {}
            Err(e) => tracing::warn!(run = run_id, "settling the event failed: {e}"),
        }
    }
}

/// Extracts a structured blocked outcome from a completed child run so parent flows propagate
/// environment preconditions instead of treating a blocked child as a normal success.
fn child_blocked_outcome(run: &RunRow) -> Option<BlockedOutcome> {
    if run.outcome.as_deref() != Some(steve_types::SignalOutcome::Blocked.as_str()) {
        return None;
    }
    let blocker = signals::extract_blocker(Some(&run.context)).unwrap_or_else(|| {
        steve_types::SignalBlocker {
            kind: steve_types::SignalBlockKind::Environment,
            code: "child_flow_blocked".into(),
            repair: steve_types::SignalRepairTarget::Devices,
            adapter: None,
            harness: None,
            node: None,
        }
    });
    let label = if run.outcome_label.trim().is_empty() {
        run.context
            .get("input")
            .and_then(|v| v.get("label"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else {
        run.outcome_label.clone()
    };
    let reason = run
        .context
        .get("reason")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(String::from);
    Some(BlockedOutcome {
        blocker,
        label,
        reason,
    })
}

/// Resume only the persisted wait for this finished child, then drive its parent.
async fn resume_waiting_parent(cx: &FlowCx, run: &RunRow) {
    let ended = matches!(run.status.as_str(), "done" | "failed" | "cancelled");
    if let (true, Some(parent)) = (ended, &run.parent_run) {
        let resumed = cx.store().write(|w| -> FlowResult<bool> {
            let node = FlowWaits(w).child_wait(parent, &run.id)?;
            let (Some(node), Some(p)) = (node, RunRows(w).get(parent)?) else {
                return Ok(false);
            };
            if p.status != "waiting" {
                return Ok(false);
            }
            let res = if run.status == "done" {
                if let Some(blocked) = child_blocked_outcome(run) {
                    json!({
                        "blocked": {
                            "blocker": blocked.blocker,
                            "label": blocked.label,
                            "reason": blocked.reason,
                        }
                    })
                } else {
                    json!({ "output": run.context.get("input").cloned().unwrap_or(Value::Null) })
                }
            } else {
                let name = FlowRows(w).identity(&run.flow_id)?.map_or_else(String::new, |(name, _)| name);
                json!({ "error": format!("子流程「{name}」没有完成：{}", crate::runs::display_text(&run).error.unwrap_or_else(|| run.status.clone())) })
            };
            resume_in(w, p, &node, res)
        });
        match resumed {
            Ok(true) => {
                if let Err(e) = drive(cx, parent).await {
                    tracing::warn!(run = %parent, "parent run: {e}");
                }
            }
            Ok(false) => {}
            Err(e) => tracing::warn!(run = %parent, "resuming the parent failed: {e}"),
        }
    }
}

/// Ends the wait of `run` at `node` with `resume` (`{output, branch?}`, `{gate}` or `{error}`):
/// deletes the wait row, stores `context.resume`, sets the run `running`. `false` when the run was
/// not waiting there (someone else woke it first).
pub fn resume_in(w: &mut W<'_>, mut run: RunRow, node: &str, resume: Value) -> FlowResult<bool> {
    if run.status != "waiting" || run.cursor.as_deref() != Some(node) {
        return Ok(false);
    }
    if !FlowWaits(w).remove(&run.id, node)? {
        return Ok(false);
    }
    let mut r = resume;
    r["node"] = json!(node);
    run.context["resume"] = r;
    run.status = "running".into();
    RunRows(w).save(&run)?;
    Ok(true)
}

/// The graph a run walks: the dry run's working copy, else the version it started on.
fn graph_of(c: &mut impl steve_store::Read, run: &RunRow) -> FlowResult<Graph> {
    if run.dry_run
        && let Some(g) = run.context.get("graph").filter(|g| g.is_object())
    {
        return Graph::from_value(g).map_err(ApiError::rule);
    }
    let g = steve_store::FlowRows(c)
        .graph(&run.flow_id, run.flow_version)?
        .ok_or_else(|| ApiError::not_found("流程"))?;
    Graph::from_value(&g).map_err(ApiError::rule)
}

fn sender_of(c: &mut impl steve_store::Read, ev: &Value) -> Value {
    let Some(party) = ev["actor_party_id"].as_str() else {
        return Value::Null;
    };
    let name = steve_store::Contacts::new(c)
        .party_names([party])
        .ok()
        .and_then(|mut names| names.remove(party))
        .unwrap_or_default();
    json!({ "name": name, "party_id": party, "account_id": ev["actor_account_id"] })
}

/// Only a live grant for the run's flow version counts.
fn granted(
    c: &mut impl steve_store::Read,
    run: &RunRow,
    g: &crate::nodes::Grant,
    now: i64,
) -> steve_store::Result<bool> {
    steve_store::GrantRows(c).flow_granted(&steve_store::FlowGrant {
        ws: &run.workspace_id,
        flow: &run.flow_id,
        version: run.flow_version,
        capability: &g.capability,
        resource_type: &g.resource_type,
        resource_id: &g.resource_id,
        at: now,
    })
}

pub fn gate_matcher(grants: &[crate::nodes::Grant]) -> Value {
    if grants.is_empty() {
        return json!({ "kind": "gate" });
    }
    let gs: Vec<Value> = grants
        .iter()
        .map(|g| json!({ "capability": g.capability, "resource_type": g.resource_type, "resource_id": g.resource_id }))
        .collect();
    json!({ "kind": "gate", "grants": gs })
}

/// The options of an approval the engine asks for: [`GATE_ALWAYS`] only when it can write a grant.
pub fn gate_options(grantable: bool) -> Vec<String> {
    let mut o = vec![GATE_YES.to_string()];
    if grantable {
        o.push(GATE_ALWAYS.to_string());
    }
    o.push(GATE_NO.to_string());
    o
}

/// Writes the grants of `matcher.grants` for the run's flow, bound to its version
/// (`scope = {"flow_version": n}`).
pub(crate) fn write_gate_grants(
    w: &mut W<'_>,
    run: &RunRow,
    matcher: &Value,
    actor: &str,
    decision_id: &str,
    now: i64,
) -> FlowResult<usize> {
    let Some(gs) = matcher["grants"].as_array() else {
        return Ok(0);
    };
    let mut n = 0;
    for g in gs {
        let (Some(cap), Some(rt), Some(rid)) = (
            g["capability"].as_str(),
            g["resource_type"].as_str(),
            g["resource_id"].as_str(),
        ) else {
            continue;
        };
        GrantRows(w).grant_flow(
            &FlowGrant {
                ws: &run.workspace_id,
                flow: &run.flow_id,
                version: run.flow_version,
                capability: cap,
                resource_type: rt,
                resource_id: rid,
                at: now,
            },
            FLOW_GRANT_UNTIL,
            actor,
            decision_id,
        )?;
        n += 1;
    }
    Ok(n)
}

/// Approved by you for this run: an `approve` node on the path, or a per-step approval.
fn approved(run: &RunRow, node: &str) -> bool {
    run.context.get("approved_by").is_some_and(|v| !v.is_null())
        || run.context["approved"][node] == json!(true)
}

/// How the walk goes on after a node.
enum Step {
    Advance {
        output: Value,
        branch: Option<String>,
        to: Option<String>,
        status: &'static str,
    },
    Wait(Box<WaitSpec>),
    Blocked(Box<BlockedOutcome>),
    Retry(String),
    Fail(String),
    /// You did not approve the effect: the run ends here.
    Refused,
}

fn label_with_prefix(run: &RunRow, label: &str) -> String {
    let prefix = run
        .context
        .get("label_prefix")
        .and_then(Value::as_str)
        .unwrap_or("");
    format!("{prefix}{label}")
}

/// Turns a node outcome into a step along `g`.
fn step_of(g: &Graph, node: &crate::graph::Node, o: NodeOutcome) -> Step {
    match o {
        NodeOutcome::Next { output, branch } => {
            let to = g.next(&node.id, branch.as_deref()).map(|e| e.to.clone());
            Step::Advance {
                output,
                branch,
                to,
                status: "ok",
            }
        }
        NodeOutcome::Stop(output) => Step::Advance {
            output,
            branch: None,
            to: None,
            status: "ok",
        },
        NodeOutcome::Wait(w) => Step::Wait(w),
        NodeOutcome::Blocked(b) => Step::Blocked(b),
        NodeOutcome::Retry(e) => Step::Retry(e),
        NodeOutcome::Fail(e) => match node.on_fail() {
            OnFail::Stop => Step::Fail(e),
            OnFail::Continue => Step::Advance {
                output: json!({ "error": e }),
                branch: None,
                to: g.next(&node.id, None).map(|x| x.to.clone()),
                status: "failed",
            },
            OnFail::Branch(l) => Step::Advance {
                output: json!({ "error": e }),
                to: g.next(&node.id, Some(&l)).map(|x| x.to.clone()),
                branch: Some(l),
                status: "failed",
            },
        },
    }
}

async fn drive_inner(cx: &FlowCx, run_id: &str) -> FlowResult<RunStatus> {
    // the graph and the sender are fixed for a run (its version is pinned, a dry run's graph and
    // the event are in its context): loaded once, on the first step
    let mut loaded: Option<(Graph, Value)> = None;
    for _ in 0..MAX_STEPS {
        let run = cx
            .store()
            .read(|r| steve_store::RunRows(r).get(run_id))?
            .ok_or_else(|| ApiError::not_found("运行"))?;
        if run.status != "running" {
            return Ok(RunStatus::parse(&run.status));
        }
        let (graph, sender) = match &mut loaded {
            Some(x) => &*x,
            slot @ None => {
                let r = cx
                    .store()
                    .read::<_, steve_store::StoreError>(|c| {
                        Ok(graph_of(c, &run).map(|g| {
                            let sender =
                                sender_of(c, run.context.get("event").unwrap_or(&Value::Null));
                            (g, sender)
                        }))
                    })
                    .map_err(ApiError::from)
                    .and_then(|result| result);
                match r {
                    Ok(x) => &*slot.insert(x),
                    Err(e) => {
                        end_failed(cx, &run, &e.to_string())?;
                        return Ok(RunStatus::Failed);
                    }
                }
            }
        };
        let Some(cursor) = run.cursor.clone() else {
            finish(cx, &run)?;
            return Ok(RunStatus::Done);
        };
        let Some(node) = graph.node(&cursor) else {
            end_failed(cx, &run, &format!("流程里没有节点「{cursor}」"))?;
            return Ok(RunStatus::Failed);
        };
        let Some(kind) = cx.nodes.get(&node.kind).cloned() else {
            end_failed(cx, &run, &format!("不认识的节点种类：{}", node.kind))?;
            return Ok(RunStatus::Failed);
        };
        let status = execution::execute_node(cx, run, graph, sender, node, kind, cursor).await?;
        match status {
            RunStatus::Running => continue,
            RunStatus::Waiting => {
                cx.wake();
                return Ok(status);
            }
            s => return Ok(s),
        }
    }
    let run = cx.store().read(|r| steve_store::RunRows(r).get(run_id))?;
    if let Some(run) = run {
        end_failed(cx, &run, "流程走了太多步，已停止")?;
    }
    Ok(RunStatus::Failed)
}

/// The approval the engine asks for before an effect nobody approved.
fn gate_wait(
    run: &RunRow,
    flow_name: &str,
    node: &crate::graph::Node,
    cfg: &Value,
    note: Option<&str>,
    grants: &[crate::nodes::Grant],
) -> WaitSpec {
    let draft: String = serde_json::to_string_pretty(cfg)
        .unwrap_or_default()
        .chars()
        .take(2000)
        .collect();
    let options = gate_options(!grants.is_empty());
    let mut sources = vec![steve_types::CardSource {
        kind: steve_types::CardSourceKind::Flow,
        label: format!("流程：{flow_name}"),
        href: Some(format!("#/flows/{}", run.flow_id)),
    }];
    if let Some(item_id) = run.work_item_id.as_deref() {
        sources.push(steve_types::CardSource {
            kind: steve_types::CardSourceKind::Item,
            label: format!("事项 {item_id}"),
            href: Some(format!("#/items/{item_id}")),
        });
    }
    let mut body = format!(
        "- **执行流程**：{flow_name}\n- **待批准步骤**：{}",
        node.name()
    );
    if let Some(n) = note.filter(|s| !s.trim().is_empty()) {
        body.push_str(&format!("\n- **说明**：{}", n.trim()));
    }
    if !draft.trim().is_empty() {
        body.push_str(&format!("\n\n```json\n{draft}\n```"));
    }
    let mut synth = steve_store::card_fallback::synthesize_card(
        "approve",
        STEP_SUBJECT,
        &run.id,
        run.work_item_id.as_deref(),
        None,
        "",
        None,
        "",
        &options,
        false,
    );
    let node_short = steve_types::clip_display_chars(node.name(), 8);
    let card = steve_types::build_template_card(&steve_types::TemplateCardInput {
        title: format!("批准流程「{node_short}」这一步？"),
        impact: "同意后，自动化流程将继续执行这项对外动作".into(),
        body,
        sources,
        options: std::mem::take(&mut synth.options),
        terms: synth.terms,
        allow_free_text: false,
        fallback_used: false,
    });
    WaitSpec {
        mode: "decision",
        until: None,
        matcher: gate_matcher(grants),
        decision: Some(NewDecision {
            workspace_id: run.workspace_id.clone(),
            kind: "approve".into(),
            subject_type: STEP_SUBJECT.into(),
            subject_id: String::new(),
            item_id: run.work_item_id.clone(),
            session_id: None,
            question: format!(
                "「{flow_name}」要执行「{}」，这是对外动作。要执行吗？{}",
                node.name(),
                note.unwrap_or("")
            ),
            draft: Some(draft),
            options: Some(options),
            requested_by: "steve".into(),
            question_template: None,
            source: None,
            wait: None,
            card: Some(card),
        }),
        output: json!({ "waiting": "approval" }),
    }
}

fn finish(cx: &FlowCx, run: &RunRow) -> FlowResult<()> {
    let now = cx.now();
    cx.store().write(|w| {
        let Some(mut r) = RunRows(w).get(&run.id)?.filter(|r| r.status == "running") else {
            return Ok(());
        };
        r.status = "done".into();
        r.ended = Some(now);
        Ok(RunRows(w).save(&r)?)
    })
}

fn end_failed(cx: &FlowCx, run: &RunRow, error: &str) -> FlowResult<()> {
    let now = cx.now();
    cx.store().write(|w| {
        let Some(mut r) = RunRows(w).get(&run.id)?.filter(|r| r.status == "running") else {
            return Ok(());
        };
        r.status = "failed".into();
        r.error = Some(error.into());
        r.outcome_label = label_with_prefix(&r, error);
        r.ended = Some(now);
        Ok(RunRows(w).save(&r)?)
    })
}

/// Opens a run of `flow` at its trigger node. `context` gets `steps: {}`.
#[allow(clippy::too_many_arguments)]
pub fn open_run(
    w: &mut W<'_>,
    f: &flows::FlowRow,
    trigger_kind: &str,
    mut context: Value,
    event_id: Option<&str>,
    dry_run: bool,
    parent: Option<&str>,
    depth: i64,
    now: i64,
) -> FlowResult<String> {
    let graph = if dry_run {
        context
            .get("graph")
            .filter(|g| g.is_object())
            .cloned()
            .unwrap_or_else(|| f.graph.clone())
    } else {
        f.graph.clone()
    };
    let trigger = Graph::from_value(&graph)
        .ok()
        .and_then(|g| g.trigger().map(|t| t.id.clone()))
        .ok_or_else(|| ApiError::rule(steve_i18n::t!("flow.graph.one_trigger")))?;
    if context.get("steps").is_none() {
        context["steps"] = json!({});
    }
    let id = RunRows(w).insert(&NewRun {
        ws: &f.workspace_id,
        flow_id: &f.id,
        flow_version: f.version,
        trigger_kind,
        status: "running",
        error: None,
        outcome_label: "",
        cursor: Some(&trigger),
        context: &context,
        now,
    })?;
    RunRows(w).set_origin(&id, event_id, dry_run, parent, depth)?;
    Ok(id)
}

/// The `flow` node: runs the child inline; a waiting child parks the parent.
pub async fn call_child(cx: &mut RunCx<'_>, flow_id: &str, input: Value) -> NodeOutcome {
    if cx.run.depth + 1 > MAX_DEPTH {
        return NodeOutcome::Fail(format!("子流程嵌套太深（最多 {MAX_DEPTH} 层）"));
    }
    if flow_id == cx.run.flow_id {
        return NodeOutcome::Fail("流程不能调用它自己".into());
    }
    let ws = cx.ws().to_string();
    let now = cx.now();
    let (parent_id, depth, dry, event_id) = (
        cx.run.id.clone(),
        cx.run.depth + 1,
        cx.dry_run,
        cx.run.event_id.clone(),
    );
    let event = cx.event().clone();
    let opened = cx.flow.store().write(|w| -> FlowResult<(String, String)> {
        let f = FlowRows(w)
            .get(flow_id)?
            .filter(|flow| flow.workspace_id == ws && !flow.deleted)
            .ok_or_else(|| ApiError::rule("没有这个子流程"))?;
        let id = open_run(
            w,
            &f,
            "flow",
            json!({ "event": event, "input": input }),
            event_id.as_deref(),
            dry,
            Some(&parent_id),
            depth,
            now,
        )?;
        Ok((id, f.name))
    });
    let (child, name) = match opened {
        Ok(x) => x,
        Err(e) => return NodeOutcome::Fail(e.to_string()),
    };
    let st = match drive_inner(cx.flow, &child).await {
        Ok(s) => s,
        Err(e) => return NodeOutcome::Fail(format!("子流程「{name}」出错：{e}")),
    };
    let row = cx
        .flow
        .store()
        .read(|r| steve_store::RunRows(r).get(&child))
        .ok()
        .flatten();
    match (st, row) {
        (RunStatus::Done, Some(r)) => {
            if let Some(blocked) = child_blocked_outcome(&r) {
                NodeOutcome::Blocked(Box::new(blocked))
            } else {
                NodeOutcome::next(r.context.get("input").cloned().unwrap_or(Value::Null))
            }
        }
        (RunStatus::Waiting, _) => NodeOutcome::Wait(Box::new(WaitSpec {
            mode: "flow",
            until: None,
            matcher: json!({ "child": child }),
            decision: None,
            output: json!({ "waiting": "flow", "run_id": child }),
        })),
        (_, r) => NodeOutcome::Fail(format!(
            "子流程「{name}」没有完成：{}",
            r.and_then(|r| crate::runs::display_text(&r).error)
                .unwrap_or_default()
        )),
    }
}

/// `POST /flows/:id/dry-run`: a dry run on `event` (or `{at}`), with `prefer` and an optional
/// working copy of the graph. Driven inline for at most 30 s. Returns the run id.
/// `event_id`: the stored event the dry run was started from (`None` for a sample); it is kept on
/// the run so the event's runs and the flow's history can show it, but never settles the event.
pub async fn dry_run(
    cx: &FlowCx,
    f: &flows::FlowRow,
    event: Value,
    event_id: Option<&str>,
    prefer: Vec<String>,
    graph: Option<Value>,
) -> FlowResult<String> {
    let now = cx.now();
    let mut ctx = json!({ "prefer": prefer, "at": now });
    if !event.is_null() {
        ctx["event"] = event;
    }
    if let Some(g) = graph {
        ctx["graph"] = g;
    }
    let id = cx
        .store()
        .write(|w| open_run(w, f, "dry_run", ctx, event_id, true, None, 0, now))?;
    drive_dry(cx, &id, DRY_RUN_LIMIT).await?;
    // a dry run never stays waiting (waits pass, approvals are simulated); a waiting sub-flow can't
    cx.store().write(|w| -> FlowResult<()> {
        if let Some(mut r) = RunRows(w)
            .get(&id)?
            .filter(|r| r.status == "waiting" || r.status == "running")
        {
            FlowWaits(w).clear(&id)?;
            r.status = "done".into();
            r.ended = Some(cx.now());
            RunRows(w).save(&r)?;
        }
        Ok(())
    })?;
    Ok(id)
}

/// Drives dry run `id` for at most `limit`, then ends it as failed if it is still running. A step
/// write the time limit cut off still commits; it is waited for first, so it cannot land on the
/// run after it was ended.
async fn drive_dry(cx: &FlowCx, id: &str, limit: Duration) -> FlowResult<()> {
    let writes = Arc::new(tokio::sync::Mutex::new(()));
    let driven = STEP_WRITES.scope(writes.clone(), drive_inner(cx, id));
    match tokio::time::timeout(limit, driven).await {
        Ok(r) => {
            r?;
        }
        Err(_) => {
            drop(writes.lock().await);
            if let Some(run) = cx.store().read(|r| steve_store::RunRows(r).get(id))? {
                end_failed(cx, &run, "试运行超过 30 秒，已停止")?;
            }
        }
    }
    Ok(())
}

/// `POST /runs/:id/cancel`: a running or waiting run → `cancelled`; its waits go. `false` when it
/// had already ended.
pub fn cancel(w: &mut W<'_>, run: &RunRow, now: i64) -> FlowResult<bool> {
    if run.status != "running" && run.status != "waiting" {
        return Ok(false);
    }
    let mut r = run.clone();
    FlowWaits(w).clear(&r.id)?;
    r.status = "cancelled".into();
    r.ended = Some(now);
    r.retry_at = None;
    RunRows(w).save(&r)?;
    if let Some(e) = &r.event_id
        && !r.dry_run
    {
        signals::settle(w, e)?;
    }
    Ok(true)
}

/// Claims persisted waits row by row. Failed attempts are isolated in existing terminal states; terminal
/// results are dispatched through the same driver completion path as successful resumes.
pub(crate) fn claim_waits_at(cx: &FlowCx, now: i64) -> FlowResult<crate::scheduler::Claims> {
    let rows = cx
        .store()
        .read(|r| FlowWaits(r).due(now, crate::scheduler::BATCH as u64))?;
    let mut out = crate::scheduler::Claims::default();
    for locator in rows {
        let result = crate::claim::row(
            cx.store(),
            "flow_waits",
            now,
            |w| FlowWaits(w).scope_at(locator),
            |w| {
                let Some(wait) = FlowWaits(w).due_at(locator, now)? else {
                    return Ok(None);
                };
                if !RunRows(w).valid_wait_state(&wait.run, &wait.node)? {
                    return Ok(RunRows(w)
                        .fail_due(&wait.run, now, "Invalid stored wait state")?
                        .then_some(wait.run));
                }
                let Some(run) = RunRows(w).get(&wait.run)? else {
                    return Ok(None);
                };
                if wait.mode == "decision" {
                    if let Some(decision_id) = wait.decision.as_deref() {
                        DecisionRows(w).settle(
                            decision_id,
                            &json!({ "expired": true, "reason": "wait_timeout" }),
                            steve_store::decision_repo::DecisionChange::Expire,
                            None,
                        )?;
                    }
                    let cancelled = cancel(w, &run, now)?;
                    if cancelled {
                        w.audit(
                            &run.workspace_id,
                            "steve",
                            "wait.timeout",
                            &run.id,
                            &json!({
                                "kind": steve_types::WaitKind::FlowWait.as_str(),
                                "mode": "decision",
                                "node": wait.node,
                                "action": steve_types::WaitTimeoutAction::Close.as_str(),
                            }),
                        )?;
                    }
                    return Ok(cancelled.then_some(wait.run));
                }
                if wait.mode == "flow" {
                    let ws = run.workspace_id.clone();
                    let res = json!({ "error": "subflow wait timed out" });
                    let resumed = resume_in(w, run, &wait.node, res)?;
                    if resumed {
                        w.audit(
                            &ws,
                            "steve",
                            "wait.timeout",
                            &wait.run,
                            &json!({
                                "kind": steve_types::WaitKind::FlowWait.as_str(),
                                "mode": "flow",
                                "node": wait.node,
                                "action": steve_types::WaitTimeoutAction::Close.as_str(),
                            }),
                        )?;
                    }
                    return Ok(resumed.then_some(wait.run));
                }
                let matcher = wait
                    .matcher
                    .and_then(|raw| serde_json::from_str(&raw).ok())
                    .unwrap_or(Value::Null);
                let res = if wait.mode == "event" {
                    json!({"output":{"timeout":true},"branch":wait::timeout_branch(&matcher,&Value::Null)})
                } else {
                    json!({"output":{"waited":wait.mode,"at":now}})
                };
                Ok(resume_in(w, run, &wait.node, res)?.then_some(wait.run))
            },
            |w, error| {
                let Some((_, run)) = FlowWaits(w).scope_at(locator)? else {
                    return Ok(None);
                };
                Ok(RunRows(w)
                    .fail_due(&run, now, &format!("Wait claim failed: {error}"))?
                    .then_some(run))
            },
        );
        match result {
            Ok(Some(id)) => out.ids.push(id),
            Ok(None) => {}
            Err(e) => out.failed(e),
        }
    }
    Ok(out)
}

/// `flow.recover` for flows (schedule runs are [`crate::scheduler::recover`]'s): a run left
/// `running` at an effectful node is not replayed but failed, with the event `need` and a `fail`
/// decision (`retry` / `drop`); others continue. Unfinished dry runs are dropped. Returns the runs
/// to drive.
pub fn recover(cx: &FlowCx) -> FlowResult<Vec<String>> {
    let now = cx.now();
    cx.store().write(|w| {
        let ids = RunRows(w).interrupted(false)?;
        let mut go = Vec::new();
        for id in ids {
            let Some(mut r) = RunRows(w).get(&id)? else {
                continue;
            };
            if r.dry_run {
                r.status = "failed".into();
                r.error = Some("Hub 重启，试运行没有完成".into());
                r.ended = Some(now);
                RunRows(w).save(&r)?;
                continue;
            }
            let graph = graph_of(w, &r).ok();
            let node = r
                .cursor
                .as_deref()
                .and_then(|c| graph.as_ref().and_then(|g| g.node(c)).cloned());
            let resumed_here = r.context.get("resume").is_some_and(|x| x["node"] == json!(r.cursor));
            let effect = node.as_ref().is_some_and(|n| cx.nodes.effectful(n))
                && !(resumed_here && r.context["resume"]["gate"] == GATE_NO);
            if !effect {
                go.push(id);
                continue;
            }
            let node_name = node.map(|n| n.name().to_string()).unwrap_or_default();
            let flow_name = FlowRows(w).identity(&r.flow_id)?.map_or_else(String::new, |(name, _)| name);
            let cursor = r.cursor.as_deref().unwrap_or("");
            let reruns = r.context["reruns"][cursor].as_u64().unwrap_or(0);
            let recover_opts = vec![RETRY.into(), DROP.into()];
            let mut recover_sources = vec![steve_types::CardSource {
                kind: steve_types::CardSourceKind::Flow,
                label: format!("流程：{flow_name}"),
                href: Some(format!("#/flows/{}", r.flow_id)),
            }];
            if let Some(item_id) = r.work_item_id.as_deref() {
                recover_sources.push(steve_types::CardSource {
                    kind: steve_types::CardSourceKind::Item,
                    label: format!("事项 {item_id}"),
                    href: Some(format!("#/items/{item_id}")),
                });
            }
            let node_short = steve_types::clip_display_chars(&node_name, 10);
            let recover_card = steve_types::build_template_card(&steve_types::TemplateCardInput {
                title: format!("「{node_short}」中断，重试吗？"),
                impact: "重试会继续执行这一步（可能再次触发外部动作），放弃则终止运行".into(),
                body: format!(
                    "- **流程名称**：{flow_name}\n- **中断步骤**：{node_name}\n- **原因**：重启期间该对外动作处于运行中，结果未知"
                ),
                sources: recover_sources,
                options: vec![
                    steve_types::CardOption {
                        id: RETRY.into(),
                        label: "重试这一步".into(),
                        effect: "从这一步重新执行，继续完成后续流程".into(),
                        recommended: false,
                    },
                    steve_types::CardOption {
                        id: DROP.into(),
                        label: "停止运行".into(),
                        effect: "保持未完成状态并终止本次流程运行".into(),
                        recommended: false,
                    },
                ],
                terms: vec![],
                allow_free_text: false,
                fallback_used: false,
            });
            let d = DecisionRows(w).open(
                &NewDecision {
                    workspace_id: r.workspace_id.clone(),
                    kind: "fail".into(),
                    subject_type: crate::budget::SUBJECT.into(),
                    subject_id: r.id.clone(),
                    item_id: r.work_item_id.clone(),
                    session_id: None,
                    question: format!(
                        "「{flow_name}」停在「{node_name}」这一步时 Hub 重启了，这一步可能没有完成。要重试吗？"
                    ),
                    draft: None,
                    options: Some(recover_opts),
                    requested_by: "steve".into(),
                    question_template: None,
                    source: Some(steve_store::DecisionSource::Revision {
                        revision: format!("recover:{cursor}:{reruns}"),
                    }),
                    wait: None,
                    card: Some(recover_card),
                },
            )?;
            r.status = "failed".into();
            r.error = Some(INTERRUPTED.into());
            r.outcome = Some("need".into());
            r.outcome_label = INTERRUPTED.into();
            r.context["decision_id"] = json!(d.id);
            r.ended = Some(now);
            RunRows(w).save(&r)?;
            if let Some(e) = &r.event_id {
                signals::settle(w, e)?;
            }
        }
        Ok(go)
    })
}

/// The waiting-for-you label an `approve` node puts on its run, removed when you answer.
pub fn release_held_outcome(r: &mut RunRow) {
    if r.context
        .get("held_outcome")
        .is_some_and(|v| v == &json!(true))
    {
        r.outcome = None;
        r.outcome_label = String::new();
        if let Some(o) = r.context.as_object_mut() {
            o.remove("held_outcome");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::FlowEnv;
    use steve_modules::testkit::{ME, WS, call, caller};

    fn steps(e: &FlowEnv, run: &str) -> usize {
        e.flow
            .store()
            .read(|r| RunRows(r).steps(run))
            .unwrap()
            .len()
    }

    /// The blocking pool is one thread and busy, so the first step's write starts only after the
    /// limit, while the writer itself is free for the end of the run.
    #[test]
    fn a_dry_run_cut_off_mid_write_waits_for_the_write_before_it_ends() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .start_paused(true)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(cut_off_dry_run());
    }

    async fn cut_off_dry_run() {
        let e = FlowEnv::new();
        let graph = json!({
            "nodes": [
                {"id": "t", "kind": "trigger", "config": {"source": "mail", "types": ["mail.new"]}},
                {"id": "a", "kind": "action", "config": {"action": "ignore", "reason": "x"}}
            ],
            "edges": [{"from": "t", "to": "a"}]
        });
        let body = json!({ "name": "f", "graph": graph });
        let (st, v) = call(
            &e.router(),
            Some(&caller(WS, ME)),
            "POST",
            "/flows",
            Some(&body),
        )
        .await;
        assert_eq!(st, 200, "{v}");
        let f = e
            .flow
            .store()
            .read::<_, steve_store::StoreError>(|c| {
                Ok(flows::own(c, WS, v["id"].as_str().unwrap()))
            })
            .unwrap()
            .unwrap();
        let now = e.flow.now();
        let ctx = json!({ "prefer": [], "at": now });
        let id = e
            .flow
            .store()
            .write(|w| open_run(w, &f, "dry_run", ctx, None, true, None, 0, now))
            .unwrap();
        let (release, resumed) = std::sync::mpsc::channel();
        let (entered, ready) = tokio::sync::oneshot::channel();
        let busy = tokio::task::spawn_blocking(move || {
            entered.send(()).unwrap();
            resumed.recv().unwrap();
        });
        ready.await.unwrap();
        let driven = drive_dry(&e.flow, &id, Duration::from_millis(50));
        tokio::pin!(driven);
        // Poll once to register the deadline and queue the write behind the occupied pool.
        std::future::poll_fn(|cx| {
            let _ = std::future::Future::poll(driven.as_mut(), cx);
            std::task::Poll::Ready(())
        })
        .await;
        tokio::time::advance(Duration::from_millis(300)).await;
        // Observe the timeout while the pool remains blocked, before allowing the write to land.
        std::future::poll_fn(|cx| {
            let _ = std::future::Future::poll(driven.as_mut(), cx);
            std::task::Poll::Ready(())
        })
        .await;
        release.send(()).unwrap();
        driven.await.unwrap();
        // the cut-off step landed before the run was ended, and nothing lands after
        let at_end = steps(&e, &id);
        busy.await.unwrap();
        steve_runtime::testkit::quiet_for(Duration::from_millis(100)).await;
        assert_eq!(at_end, 1);
        assert_eq!(steps(&e, &id), at_end);
        let run = e
            .flow
            .store()
            .read(|r| steve_store::RunRows(r).get(&id))
            .unwrap()
            .unwrap();
        assert_eq!(run.status, "failed");
        assert_eq!(run.cursor.as_deref(), Some("a"));
    }
}
