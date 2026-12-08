//! Goal progress, derived step state, event-driven watches, stale/wait alarms,
//! discovered-goal proposal settlement, and coalesced planning ticks (`#1206`).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use steve_flow::FlowResult;
use steve_flow::alarms::{AlarmFired, AlarmLine, AlarmSource, Want};
use steve_modules::decisions::{self, DecisionCx, DecisionHandler, DecisionOutcome};
use steve_modules::{ApiError, ApiResult};
use steve_store::digest::{Change, NewChange, Todo, TodoWaitRow, Todos};
use steve_store::goals::{
    GOAL_ALARM_TOPIC, GOAL_WATCH_TOPIC, GoalPendingTicks, GoalProposals, GoalWatchEvent,
};
use steve_store::outbox::{Applied, Consumer, Event, Since};
use steve_store::{
    Decision, DecisionRows, ItemReads, R, Read, Store, StoreError, Views, W, decision_repo,
};
use steve_types::{
    DecisionStatus, GOAL_LOG_LIMIT, GOAL_TICK_COALESCE_MS, GoalLogEntry, GoalStepPreview,
    GoalSummary, ItemOutcome, ItemState, ItemWait, PartyId, STEP_STALE_DEFAULT_MS,
    STEP_STALE_MIN_SAMPLES, STEVE_ACTIVE_GOALS_MAX, StepState, StepWait, StepWaitRow, TodoAssignee,
};

use crate::todo;

pub const STEP_ALARM_FAMILY: &str = "goal_step";
pub const TICK_ALARM_FAMILY: &str = "goal_tick";

/// Minimum member-wait p90 bound equal to the coalesce window so transient waits do not instantly fire stale.
const MIN_STALE_WINDOW_MS: i64 = GOAL_TICK_COALESCE_MS;

/// Snapshot passed to pure [`step_state`] derivation.
#[derive(Clone)]
pub struct StepSnapshot<'a> {
    pub todo: &'a Todo,
    pub waits: &'a [TodoWaitRow],
}

/// Resolved external objects referenced by a goal step.
#[derive(Debug, Clone, Default)]
pub struct StepLinks {
    pub item: Option<steve_types::view::ItemView>,
    pub decision: Option<Decision>,
    pub party_replied: bool,
    pub decision_id: Option<String>,
    pub last_wait_since: Option<i64>,
}

fn is_owner_blocking_decision_kind(kind: &str) -> bool {
    matches!(
        kind,
        "accept" | "approve" | "ask" | "propose" | "confirm" | "choose"
    )
}

fn item_is_waiting(item: &steve_types::view::ItemView) -> bool {
    matches!(item.state, ItemState::Closing { .. })
        || item.waits.iter().any(|w| {
            matches!(
                w,
                ItemWait::Prerequisite
                    | ItemWait::Workflow
                    | ItemWait::Operation
                    | ItemWait::Dispatching
                    | ItemWait::Queued
                    | ItemWait::Delivery
            )
        })
}

/// Pure deterministic state derivation for one Steve goal step.
pub fn step_state(
    step: &StepSnapshot<'_>,
    links: &StepLinks,
    stale_after_ms: i64,
    now: i64,
) -> StepState {
    // 1. Open decision card on the step wait or linked item always needs the owner first.
    if let Some(d) = &links.decision
        && d.status == DecisionStatus::Open
        && is_owner_blocking_decision_kind(&d.kind)
    {
        return StepState::NeedsOwner;
    }
    if let Some(item) = &links.item
        && !matches!(item.state, ItemState::Closed { .. })
        && item.waits.contains(&ItemWait::Decision)
    {
        return StepState::NeedsOwner;
    }

    // 2. Linked item terminal & paused states take precedence over unclosed todos.state.
    if let Some(item) = &links.item {
        match &item.state {
            ItemState::Closed { outcome, .. } => match outcome {
                ItemOutcome::Finished => return StepState::Done,
                ItemOutcome::Cancelled => return StepState::Cancelled,
                ItemOutcome::Failed => return StepState::Stuck,
            },
            ItemState::Paused => return StepState::Stuck,
            ItemState::Ready | ItemState::Active | ItemState::Closing { .. } => {}
        }
    }

    // 3. Explicit terminal state persisted on `todos.state`.
    match step.todo.state.as_str() {
        "done" => return StepState::Done,
        "dropped" => return StepState::Cancelled,
        _ => {}
    }

    // 4. Settled linked decision (with no open item driving ongoing execution).
    if links.item.is_none()
        && let Some(d) = &links.decision
        && d.status != DecisionStatus::Open
    {
        return StepState::Done;
    }

    let stale_after = stale_after_ms.max(MIN_STALE_WINDOW_MS);
    let last_change = [
        Some(step.todo.updated),
        links.item.as_ref().map(|i| i.updated.0),
        links.last_wait_since,
    ]
    .into_iter()
    .flatten()
    .max()
    .unwrap_or(step.todo.updated);

    // 5. Open linked item states (Running / Waiting / Stuck on staleness).
    if let Some(item) = &links.item {
        if now.saturating_sub(last_change) >= stale_after {
            return StepState::Stuck;
        }
        return if item_is_waiting(item) {
            StepState::Waiting
        } else {
            StepState::Running
        };
    }

    // 6. Durable wait rows on the step (`time` / `party`).
    for w in step.waits {
        if w.kind == "time"
            && let Ok(until) = w.r#ref.parse::<i64>()
        {
            if until > now {
                return StepState::WaitingUntil(until);
            }
            if now.saturating_sub(until) >= stale_after {
                return StepState::Stuck;
            }
        }
    }
    for w in step.waits {
        if w.kind == "party" {
            if !links.party_replied {
                if now.saturating_sub(w.since) >= stale_after {
                    return StepState::Stuck;
                }
                return StepState::WaitingOn(PartyId::from(w.r#ref.as_str()));
            }
            if now.saturating_sub(last_change) >= stale_after {
                return StepState::Stuck;
            }
            return StepState::Running;
        }
    }

    // 7. Nothing linked yet.
    StepState::NotStarted
}

/// Computes this member's p90 step/wait stale threshold, falling back to `STEP_STALE_DEFAULT_MS`.
pub fn member_stale_after_ms(c: &mut impl Read, ws: &str, owner: &str) -> Result<i64, StoreError> {
    let mut durations = Todos(c).member_wait_durations_ms(ws, owner, 200)?;
    durations.retain(|d| *d > 0);
    if durations.len() < STEP_STALE_MIN_SAMPLES {
        return Ok(STEP_STALE_DEFAULT_MS);
    }
    durations.sort_unstable();
    let rank = ((durations.len() * 9) + 9) / 10;
    let idx = rank.saturating_sub(1).min(durations.len() - 1);
    Ok(durations[idx].max(MIN_STALE_WINDOW_MS))
}

/// Loads all linked objects referenced by one step so [`step_state`] stays completely pure.
pub fn load_step_links(
    c: &mut (impl Read + Views),
    ws: &str,
    step: &Todo,
    waits: &[TodoWaitRow],
) -> Result<StepLinks, StoreError> {
    let mut links = StepLinks {
        last_wait_since: waits.iter().map(|w| w.since).max(),
        ..Default::default()
    };

    let item_id = step
        .item_id
        .as_deref()
        .or_else(|| {
            waits
                .iter()
                .find(|w| w.kind == "item")
                .map(|w| w.r#ref.as_str())
        })
        .map(str::to_owned);
    if let Some(ref item_id) = item_id {
        links.item = c
            .item_views()
            .of(ws, std::slice::from_ref(item_id))?
            .into_iter()
            .next();
    }

    if let Some(dec_wait) = waits.iter().find(|w| w.kind == "decision")
        && let Some(dec) = DecisionRows(c).get(&dec_wait.r#ref)?
    {
        links.decision_id = Some(dec.id.clone());
        links.decision = Some(dec);
    }
    if links.decision.is_none()
        && let Some(ref item_id) = item_id
    {
        let open = decision_repo::open_item_decisions(c, item_id)?;
        if let Some(dec) = open
            .into_iter()
            .find(|d| d.workspace_id == ws && is_owner_blocking_decision_kind(&d.kind))
        {
            links.decision_id = Some(dec.id.clone());
            links.decision = Some(dec);
        }
    }

    for w in waits {
        if w.kind == "party" && Todos(c).has_party_reply_since(ws, &w.r#ref, w.since)? {
            links.party_replied = true;
            break;
        }
    }

    Ok(links)
}

/// True while any item or decision linked to `step` is still open (manual completion refused).
pub fn has_open_linked_object(
    c: &mut impl Read,
    ws: &str,
    step: &Todo,
) -> Result<bool, StoreError> {
    let waits = Todos(c).waits(&step.id)?;
    let mut item_ids = BTreeSet::new();
    if let Some(ref id) = step.item_id {
        item_ids.insert(id.clone());
    }
    for w in &waits {
        if w.kind == "item" {
            item_ids.insert(w.r#ref.clone());
        } else if w.kind == "decision"
            && let Some(d) = DecisionRows(c).get(&w.r#ref)?
            && d.workspace_id == ws
            && d.status == DecisionStatus::Open
        {
            return Ok(true);
        }
    }
    for item_id in item_ids {
        if let Some(status) = ItemReads(c).item_outcome_or_phase(ws, &item_id)?
            && !matches!(status.as_str(), "completed" | "cancelled" | "failed")
        {
            return Ok(true);
        }
        if !decision_repo::open_item_decisions(c, &item_id)?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn waits_to_rows(waits: &[TodoWaitRow], links: &StepLinks) -> Vec<StepWaitRow> {
    waits
        .iter()
        .filter_map(|w| {
            let parsed = StepWait::from_parts(&w.kind, &w.r#ref).ok()?;
            let label = match &parsed {
                StepWait::Item(id) => links
                    .item
                    .as_ref()
                    .filter(|it| it.id.as_str() == id.as_str())
                    .map(|it| it.title.clone()),
                StepWait::Decision(id) => links
                    .decision
                    .as_ref()
                    .filter(|d| d.id.as_str() == id.as_str())
                    .map(|d| d.question.clone()),
                StepWait::Time(_) | StepWait::Party(_) => None,
            };
            Some(StepWaitRow {
                wait: parsed,
                since: w.since,
                label,
            })
        })
        .collect()
}

fn done_via_for_step(step: &Todo, state: &StepState) -> Option<String> {
    if *state != StepState::Done {
        return None;
    }
    if step.writer.starts_with("rule:") {
        Some(step.writer.clone())
    } else if step.item_id.is_some() {
        Some("rule:item".into())
    } else if step.state == "done" {
        Some("manual".into())
    } else {
        None
    }
}

/// Computes derived [`GoalSummary`] for a goal, including ordered steps and top preview step.
pub fn compute_goal_summary(
    c: &mut (impl Read + Views),
    ws: &str,
    goal: &Todo,
    now: i64,
) -> Result<GoalSummary, StoreError> {
    let steps = Todos(c).steve_steps_of_goal(ws, &goal.id)?;
    let step_ids: Vec<String> = steps.iter().map(|s| s.id.clone()).collect();
    let all_waits = Todos(c).waits_for_ids(&step_ids)?;
    let stale_after_ms = member_stale_after_ms(c, ws, &goal.owner)?;

    let mut waits_by_step: BTreeMap<String, Vec<TodoWaitRow>> = BTreeMap::new();
    for w in all_waits {
        waits_by_step.entry(w.todo_id.clone()).or_default().push(w);
    }

    let mut previews = Vec::with_capacity(steps.len());
    let (mut done_steps, mut needs_owner_count, mut stuck_count, mut cancelled_count) =
        (0usize, 0usize, 0usize, 0usize);

    for step in &steps {
        let waits = waits_by_step
            .get(&step.id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let links = load_step_links(c, ws, step, waits)?;
        let derived = step_state(
            &StepSnapshot { todo: step, waits },
            &links,
            stale_after_ms,
            now,
        );
        match derived {
            StepState::Done => done_steps += 1,
            StepState::NeedsOwner => needs_owner_count += 1,
            StepState::Stuck => stuck_count += 1,
            StepState::Cancelled => cancelled_count += 1,
            _ => {}
        }
        let item_id = links
            .item
            .as_ref()
            .map(|it| it.id.as_str().to_owned())
            .or_else(|| step.item_id.clone())
            .or_else(|| {
                waits
                    .iter()
                    .find(|w| w.kind == "item")
                    .map(|w| w.r#ref.clone())
            });
        previews.push(GoalStepPreview {
            id: step.id.clone(),
            text: step.fields.text.clone(),
            item_title: links.item.as_ref().map(|it| it.title.clone()),
            item_id,
            decision_id: links.decision_id.clone(),
            waits: waits_to_rows(waits, &links),
            updated_at: step.updated,
            done_via: done_via_for_step(step, &derived),
            state: derived,
        });
    }

    let preview_step = previews
        .iter()
        .enumerate()
        .min_by_key(|(idx, s)| (s.state.exception_rank(), *idx))
        .map(|(_, s)| s.clone());

    let top_state =
        preview_step
            .as_ref()
            .map(|s| s.state.clone())
            .unwrap_or(match goal.state.as_str() {
                "done" => StepState::Done,
                "dropped" => StepState::Cancelled,
                _ => StepState::NotStarted,
            });

    Ok(GoalSummary {
        goal_id: goal.id.clone(),
        done_steps,
        total_steps: previews.len(),
        needs_owner_count,
        stuck_count,
        cancelled_count,
        top_state,
        preview_step,
        steps: previews,
    })
}

fn summarize_change(ch: &Change) -> String {
    if let Some(s) = ch.after.get("summary").and_then(Value::as_str)
        && !s.is_empty()
    {
        return s.to_owned();
    }
    match ch.op.as_str() {
        "todo_state" => {
            let state = ch
                .after
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("updated");
            let via = ch.after.get("via").and_then(Value::as_str).unwrap_or("");
            if via.is_empty() {
                format!("step -> {state}")
            } else {
                format!("step -> {state} ({via})")
            }
        }
        "todo" => "created".into(),
        "todo_edit" => "updated".into(),
        other => other.to_owned(),
    }
}

/// Chronological wake-up and state-change audit log for `goal_id` and its steps.
pub fn goal_log(c: &mut R<'_>, ws: &str, goal_id: &str) -> Result<Vec<GoalLogEntry>, StoreError> {
    let steps = Todos(c).steve_steps_of_goal(ws, goal_id)?;
    let mut targets = Vec::with_capacity(1 + steps.len());
    targets.push(goal_id.to_owned());
    for s in steps {
        targets.push(s.id);
    }
    let mut rows = c
        .digest_changes()
        .for_targets(ws, &targets, GOAL_LOG_LIMIT)?;
    rows.reverse();
    Ok(rows
        .into_iter()
        .map(|ch| GoalLogEntry {
            summary: summarize_change(&ch),
            id: ch.id,
            at: ch.created,
            target_id: ch.target,
            kind: ch.op,
            actor: ch.writer,
        })
        .collect())
}

// ── Derived state for one standalone Steve step ──────────────────────────────

pub fn derive_single_step(
    c: &mut (impl Read + Views),
    ws: &str,
    step: &Todo,
    now: i64,
) -> Result<(Vec<StepWaitRow>, StepState), StoreError> {
    let raw_waits = Todos(c).waits(&step.id)?;
    let links = load_step_links(c, ws, step, &raw_waits)?;
    let stale_after_ms = member_stale_after_ms(c, ws, &step.owner)?;
    let state = step_state(
        &StepSnapshot {
            todo: step,
            waits: &raw_waits,
        },
        &links,
        stale_after_ms,
        now,
    );
    Ok((waits_to_rows(&raw_waits, &links), state))
}

// ── Alarm sources (`GoalStepAlarms`, `GoalTickAlarms`) ───────────────────────

pub struct GoalStepAlarms;

impl AlarmSource for GoalStepAlarms {
    fn family(&self) -> &'static str {
        STEP_ALARM_FAMILY
    }

    fn plan(&self, c: &mut W<'_>, ws: &str, id: &str, now: i64) -> FlowResult<Vec<Want>> {
        let Some(step) = Todos(c).get(ws, id)? else {
            return Ok(Vec::new());
        };
        if step.fields.assignee != TodoAssignee::Steve.as_str()
            || step.fields.parent.is_none()
            || step.state != "open"
        {
            return Ok(Vec::new());
        }
        let waits = Todos(c).waits(&step.id)?;
        let links = load_step_links(c, ws, &step, &waits)?;
        let stale_after_ms = member_stale_after_ms(c, ws, &step.owner)?.max(MIN_STALE_WINDOW_MS);
        let derived = step_state(
            &StepSnapshot {
                todo: &step,
                waits: &waits,
            },
            &links,
            stale_after_ms,
            now,
        );
        if derived.is_terminal() || derived == StepState::NeedsOwner {
            return Ok(Vec::new());
        }

        let mut wants = Vec::new();
        let mut time_due = None;
        for w in &waits {
            if w.kind == "time"
                && let Ok(t) = w.r#ref.parse::<i64>()
                && t > now
            {
                time_due = Some(t);
                wants.push(Want {
                    owner: step.owner.clone(),
                    kind: "goal_time",
                    planned_for: t,
                    fire_at: t,
                    stale_at: None,
                });
            }
        }

        let has_watch = links.item.is_some() || !waits.is_empty();
        if has_watch && derived != StepState::Stuck {
            let base = time_due.unwrap_or_else(|| {
                [
                    Some(step.updated),
                    links.item.as_ref().map(|i| i.updated.0),
                    links.last_wait_since,
                ]
                .into_iter()
                .flatten()
                .max()
                .unwrap_or(step.updated)
            });
            let stale_at = base + stale_after_ms;
            if stale_at > now {
                wants.push(Want {
                    owner: step.owner,
                    kind: "goal_stale",
                    planned_for: stale_at,
                    fire_at: stale_at,
                    stale_at: None,
                });
            }
        }
        Ok(wants)
    }

    fn line(
        &self,
        c: &mut W<'_>,
        ws: &str,
        id: &str,
        _kind: &str,
    ) -> FlowResult<Option<AlarmLine>> {
        let Some(step) = Todos(c).get(ws, id)? else {
            return Ok(None);
        };
        if step.state != "open" || step.fields.assignee != TodoAssignee::Steve.as_str() {
            return Ok(None);
        }
        Ok(Some(AlarmLine {
            subject: format!("{STEP_ALARM_FAMILY}:{id}"),
            text: step.fields.text,
            detail: None,
            link: step.fields.parent.map(|g| format!("#/todos/{g}")),
            planned_for: None,
        }))
    }
}

pub struct GoalTickAlarms;

impl AlarmSource for GoalTickAlarms {
    fn family(&self) -> &'static str {
        TICK_ALARM_FAMILY
    }

    fn plan(&self, c: &mut W<'_>, ws: &str, id: &str, _now: i64) -> FlowResult<Vec<Want>> {
        let Some(tick) = GoalPendingTicks(c).get(ws, id)? else {
            return Ok(Vec::new());
        };
        Ok(vec![Want {
            owner: tick.owner,
            kind: "goal_tick",
            planned_for: tick.first_at,
            fire_at: tick.fire_at,
            stale_at: None,
        }])
    }

    fn line(
        &self,
        c: &mut W<'_>,
        ws: &str,
        id: &str,
        _kind: &str,
    ) -> FlowResult<Option<AlarmLine>> {
        let Some(tick) = GoalPendingTicks(c).get(ws, id)? else {
            return Ok(None);
        };
        let Some(goal) = Todos(c).get(ws, id)? else {
            return Ok(None);
        };
        Ok(Some(AlarmLine {
            subject: format!("{TICK_ALARM_FAMILY}:{id}"),
            text: goal.fields.text,
            detail: None,
            link: Some(format!("#/todos/{}", tick.goal_id)),
            planned_for: None,
        }))
    }
}

// ── Goal proposal decision handler ────────────────────────────────────────────

/// Decision handler for `subject_type = "goal_proposal"` (discovered goals proposed during `GoalTick`).
#[derive(Debug, Default, Clone, Copy)]
pub struct GoalProposalDecisions;

impl DecisionHandler for GoalProposalDecisions {
    fn resolve(&self, tx: &mut W<'_>, cx: &DecisionCx, d: &Decision) -> ApiResult<DecisionOutcome> {
        let proposal = GoalProposals(tx)
            .by_decision(&d.id)?
            .or_else(|| GoalProposals(tx).get(&d.subject_id).ok().flatten())
            .ok_or_else(|| ApiError::not_found("goal proposal"))?;
        if proposal.workspace_id != cx.ws {
            return Err(ApiError::not_found("goal proposal"));
        }
        if proposal.state != "open" {
            return Err(ApiError::conflict(steve_i18n::t!(
                "modules.decision.already_handled"
            )));
        }

        let now = steve_store::now();
        let accept = matches!(cx.choice, "accept" | "yes" | "allow");
        if accept {
            if Todos(tx).active_steve_goal_count(cx.ws, &proposal.owner)? >= STEVE_ACTIVE_GOALS_MAX
            {
                return Err(ApiError::rule(steve_i18n::t!(
                    "digest.todo.goal_limit",
                    max = STEVE_ACTIVE_GOALS_MAX
                )));
            }
            let goal_id = todo::create(
                tx,
                &todo::NewTodo {
                    ws: cx.ws,
                    owner: &proposal.owner,
                    text: &proposal.text,
                    kind: "goal",
                    assignee: TodoAssignee::Steve,
                    target_date: proposal.target_date.as_deref(),
                    matter: proposal.matter_id.as_deref(),
                    source: "agent",
                    writer: "steve",
                    ..Default::default()
                },
                now,
            )
            .map_err(|e| match todo::message(&e) {
                Some(msg) => ApiError::rule(msg),
                None => e.into(),
            })?;
            GoalProposals(tx).mark_accepted(&proposal.id, &goal_id, now)?;
            tx.digest_changes().record(NewChange {
                ws: cx.ws,
                run: "goal_proposal",
                writer: cx.actor,
                op: "goal_wake",
                target: &goal_id,
                packet: None,
                before: &json!({}),
                after: &json!({
                    "goal": goal_id,
                    "proposal_id": proposal.id,
                    "decision_id": d.id,
                    "summary": format!("goal accepted from proposal ({})", proposal.id),
                }),
                now,
            })?;
        } else {
            GoalProposals(tx).mark_rejected(&proposal.id, now)?;
        }

        Ok(decisions::choice_result(cx).into())
    }

    fn before_undo(&self, tx: &mut W<'_>, d: &Decision) -> ApiResult<()> {
        let Some(p) = GoalProposals(tx)
            .by_decision(&d.id)?
            .or(GoalProposals(tx).get(&d.subject_id)?)
        else {
            return Err(ApiError::not_found("goal proposal"));
        };
        if p.workspace_id != d.workspace_id {
            return Err(ApiError::not_found("goal proposal"));
        }
        if let Some(ref goal_id) = p.goal_id
            && let Some(goal) = Todos(tx).get(&d.workspace_id, goal_id)?
        {
            if goal.state != "open" || Todos(tx).has_children(goal_id)? {
                return Err(ApiError::rule(steve_i18n::t!("digest.change.todo_moved")));
            }
            todo::delete(tx, &d.workspace_id, goal_id)?;
        }
        GoalProposals(tx).reopen(&p.id, steve_store::now())?;
        Ok(())
    }

    fn expire(&self, tx: &mut W<'_>, d: &Decision) -> ApiResult<()> {
        if let Some(p) = GoalProposals(tx)
            .by_decision(&d.id)?
            .or(GoalProposals(tx).get(&d.subject_id)?)
            && p.workspace_id == d.workspace_id
            && p.state == "open"
        {
            GoalProposals(tx).mark_rejected(&p.id, steve_store::now())?;
        }
        Ok(())
    }
}

// ── Event-driven wake-up consumers & tick dispatcher sink ─────────────────────

/// Enqueues a silent `TurnCause::GoalTick` planning turn in the principal's main thread.
/// Decoupled from `steve-core` via a trait implemented in `steve-hub` (`layering.rs`).
pub trait GoalTickSink: Send + Sync {
    fn enqueue_goal_tick(
        &self,
        ws: &str,
        owner: &str,
        goal_id: &str,
        triggers: &[String],
        now: i64,
    ) -> std::result::Result<(), String>;
}

pub struct GoalWatchConsumer {
    pub coalesce_ms: i64,
}

impl Default for GoalWatchConsumer {
    fn default() -> Self {
        Self {
            coalesce_ms: GOAL_TICK_COALESCE_MS,
        }
    }
}

fn goal_id_of_step(step: &Todo) -> Option<&str> {
    if step.fields.kind == "goal" {
        Some(step.id.as_str())
    } else {
        step.fields.parent.as_deref()
    }
}

fn record_step_rule_close(
    w: &mut W<'_>,
    ws: &str,
    step: &Todo,
    goal_id: &str,
    new_state: &str,
    rule_writer: &str,
    reason: &str,
    now: i64,
) -> Result<(), StoreError> {
    Todos(w).set_state_with_writer(
        ws,
        &step.id,
        new_state,
        step.item_id.as_deref(),
        Some(rule_writer),
        now,
    )?;
    let summary = format!("step `{}` -> {} ({})", step.fields.text, new_state, reason);
    w.digest_changes().record(NewChange {
        ws,
        run: &format!("goal:{goal_id}"),
        writer: rule_writer,
        op: "todo_state",
        target: &step.id,
        packet: None,
        before: &json!({
            "state": step.state,
            "item": step.item_id,
            "writer": step.writer,
        }),
        after: &json!({
            "todo": step.id,
            "goal": goal_id,
            "state": new_state,
            "item": step.item_id,
            "via": rule_writer,
            "summary": summary,
        }),
        now,
    })?;
    crate::emit(w, ws, &step.id);
    crate::emit(w, ws, goal_id);
    Ok(())
}

fn record_goal_log(
    w: &mut W<'_>,
    ws: &str,
    goal_id: &str,
    writer: &str,
    trigger: &str,
    summary: &str,
    now: i64,
) -> Result<(), StoreError> {
    w.digest_changes().record(NewChange {
        ws,
        run: &format!("goal:{goal_id}"),
        writer,
        op: "goal_wake",
        target: goal_id,
        packet: None,
        before: &json!({}),
        after: &json!({
            "goal": goal_id,
            "trigger": trigger,
            "summary": summary,
        }),
        now,
    })?;
    crate::emit(w, ws, goal_id);
    Ok(())
}

fn queue_coalesced_tick(
    w: &mut W<'_>,
    ws: &str,
    goal_id: &str,
    owner: &str,
    trigger: &str,
    now: i64,
    coalesce_ms: i64,
    summary: &str,
) -> Result<(), StoreError> {
    let coalesced =
        GoalPendingTicks(w).upsert_coalesced(ws, goal_id, owner, trigger, now, coalesce_ms)?;
    if coalesced {
        metrics::counter!("steve_goal_tick_coalesced_total").increment(1);
    }
    record_goal_log(w, ws, goal_id, "system:goal_watch", trigger, summary, now)?;
    Ok(())
}

impl Consumer for GoalWatchConsumer {
    fn id(&self) -> &'static str {
        "digest.goal_watch"
    }

    fn topic(&self) -> &'static str {
        GOAL_WATCH_TOPIC
    }

    fn since(&self) -> Since {
        Since::Start
    }

    fn apply(
        &self,
        w: &mut W<'_>,
        ev: &Event,
    ) -> std::result::Result<Applied, steve_store::outbox::ConsumeError> {
        let Ok(event) = serde_json::from_value::<GoalWatchEvent>(ev.payload.clone()) else {
            return Err(steve_store::outbox::ConsumeError::Reject(
                "invalid goal.watch payload".into(),
            ));
        };
        let ws = ev.workspace_id.as_str();
        let now = ev.created;

        let raw_steps = match &event {
            GoalWatchEvent::ItemChanged { item_id } => Todos(w).steps_watching_item(ws, item_id)?,
            GoalWatchEvent::DecisionOpened {
                decision_id,
                item_id,
            }
            | GoalWatchEvent::DecisionSettled {
                decision_id,
                item_id,
            } => Todos(w).steps_watching_decision(ws, decision_id, item_id.as_deref())?,
            GoalWatchEvent::PartyReplied { party_id, .. } => {
                Todos(w).steps_watching_party(ws, party_id)?
            }
        };

        let mut seen = BTreeSet::new();
        let mut wake_goals: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
        let mut observed_goals: BTreeMap<String, (String, String)> = BTreeMap::new();

        for step in raw_steps {
            if !seen.insert(step.id.clone()) {
                continue;
            }
            let Some(goal_id) = goal_id_of_step(&step).map(str::to_owned) else {
                continue;
            };
            observed_goals
                .entry(goal_id.clone())
                .or_insert_with(|| (step.owner.clone(), format!("watch:{}", step.id)));

            let waits = Todos(w).waits(&step.id)?;
            let links = load_step_links(w, ws, &step, &waits)?;
            let stale_after_ms = member_stale_after_ms(w, ws, &step.owner)?;
            let derived = step_state(
                &StepSnapshot {
                    todo: &step,
                    waits: &waits,
                },
                &links,
                stale_after_ms,
                now,
            );
            metrics::counter!(
                "steve_goal_step_state_total",
                "state" => derived.metric_label()
            )
            .increment(1);

            match &event {
                GoalWatchEvent::ItemChanged { item_id } => {
                    if derived == StepState::Done && step.state == "open" {
                        record_step_rule_close(
                            w,
                            ws,
                            &step,
                            &goal_id,
                            "done",
                            "rule:item",
                            &format!("item {item_id} finished"),
                            now,
                        )?;
                        wake_goals
                            .entry(goal_id.clone())
                            .or_insert_with(|| (step.owner.clone(), Vec::new()))
                            .1
                            .push(format!("step_done:{}", step.id));
                    } else if derived == StepState::Cancelled && step.state == "open" {
                        record_step_rule_close(
                            w,
                            ws,
                            &step,
                            &goal_id,
                            "dropped",
                            "rule:item",
                            &format!("item {item_id} cancelled"),
                            now,
                        )?;
                        wake_goals
                            .entry(goal_id.clone())
                            .or_insert_with(|| (step.owner.clone(), Vec::new()))
                            .1
                            .push(format!("step_cancelled:{}", step.id));
                    } else if derived == StepState::Stuck {
                        wake_goals
                            .entry(goal_id.clone())
                            .or_insert_with(|| (step.owner.clone(), Vec::new()))
                            .1
                            .push(format!("step_stuck:{}", step.id));
                    }
                }
                GoalWatchEvent::DecisionOpened { decision_id, .. } => {
                    record_goal_log(
                        w,
                        ws,
                        &goal_id,
                        "system:goal_watch",
                        "needs_owner",
                        &format!("step `{}` needs owner ({decision_id})", step.fields.text),
                        now,
                    )?;
                }
                GoalWatchEvent::DecisionSettled { decision_id, .. } => {
                    if derived == StepState::Done && step.state == "open" {
                        record_step_rule_close(
                            w,
                            ws,
                            &step,
                            &goal_id,
                            "done",
                            "rule:decision",
                            &format!("decision {decision_id} settled"),
                            now,
                        )?;
                        wake_goals
                            .entry(goal_id.clone())
                            .or_insert_with(|| (step.owner.clone(), Vec::new()))
                            .1
                            .push(format!("decision_settled:{}", step.id));
                    } else {
                        wake_goals
                            .entry(goal_id.clone())
                            .or_insert_with(|| (step.owner.clone(), Vec::new()))
                            .1
                            .push(format!("decision_settled:{decision_id}"));
                    }
                }
                GoalWatchEvent::PartyReplied {
                    party_id,
                    message_id,
                } => {
                    wake_goals
                        .entry(goal_id.clone())
                        .or_insert_with(|| (step.owner.clone(), Vec::new()))
                        .1
                        .push(format!("party_replied:{party_id}:{message_id}"));
                }
            }
        }

        // Also queue a planning turn when every step of an open goal is terminal.
        for (goal_id, (owner, _)) in &observed_goals {
            let Some(goal) = Todos(w).get(ws, goal_id)? else {
                continue;
            };
            if goal.state != "open" || goal.fields.kind != "goal" {
                continue;
            }
            let summary = compute_goal_summary(w, ws, &goal, now)?;
            if summary.total_steps > 0
                && summary.steps.iter().all(|s| s.state.is_terminal())
                && !wake_goals.contains_key(goal_id)
            {
                wake_goals
                    .entry(goal_id.clone())
                    .or_insert_with(|| (owner.clone(), Vec::new()))
                    .1
                    .push(format!("all_steps_terminal:{goal_id}"));
            }
        }

        let count = wake_goals.len();
        for (goal_id, (owner, triggers)) in wake_goals {
            let primary = triggers.first().cloned().unwrap_or_else(|| "watch".into());
            let summary = format!("wake queued ({})", triggers.join(", "));
            queue_coalesced_tick(
                w,
                ws,
                &goal_id,
                &owner,
                &primary,
                now,
                self.coalesce_ms,
                &summary,
            )?;
        }

        Ok(Applied::noted(format!("watched:{count}")))
    }
}

pub struct GoalAlarmConsumer {
    pub sink: std::sync::Arc<dyn GoalTickSink>,
    pub coalesce_ms: i64,
}

impl GoalAlarmConsumer {
    pub fn new(sink: std::sync::Arc<dyn GoalTickSink>) -> Self {
        Self {
            sink,
            coalesce_ms: GOAL_TICK_COALESCE_MS,
        }
    }
}

fn tick_trigger_bucket(triggers: &[String]) -> &'static str {
    let first = triggers.first().map(String::as_str).unwrap_or("");
    if first.starts_with("step_done") || first.starts_with("decision_settled") {
        "step_done"
    } else if first.starts_with("step_cancelled") {
        "step_cancelled"
    } else if first.starts_with("step_stuck") || first.starts_with("step_stale") {
        "step_stuck"
    } else if first.starts_with("time_due") {
        "time_due"
    } else if first.starts_with("party_replied") {
        "party_replied"
    } else if first.starts_with("all_steps_terminal") {
        "goal_ready"
    } else {
        "other"
    }
}

impl Consumer for GoalAlarmConsumer {
    fn id(&self) -> &'static str {
        "digest.goal_alarm"
    }

    fn topic(&self) -> &'static str {
        GOAL_ALARM_TOPIC
    }

    fn since(&self) -> Since {
        Since::Start
    }

    fn apply(
        &self,
        w: &mut W<'_>,
        ev: &Event,
    ) -> std::result::Result<Applied, steve_store::outbox::ConsumeError> {
        let Ok(fired) = serde_json::from_value::<AlarmFired>(ev.payload.clone()) else {
            return Err(steve_store::outbox::ConsumeError::Reject(
                "invalid goal.alarm payload".into(),
            ));
        };
        let ws = ev.workspace_id.as_str();
        let now = fired.at.unwrap_or(ev.created);
        let mut dispatches: Vec<(String, String, String, Vec<String>)> = Vec::new();

        match fired.kind.as_str() {
            "goal_stale" | "goal_time" => {
                for line in fired.lines {
                    let Some(step_id) = line.subject.strip_prefix("goal_step:") else {
                        continue;
                    };
                    let Some(step) = Todos(w).get(ws, step_id)? else {
                        continue;
                    };
                    let Some(goal_id) = goal_id_of_step(&step).map(str::to_owned) else {
                        continue;
                    };
                    let trigger = if fired.kind == "goal_stale" {
                        metrics::counter!("steve_goal_step_stale_total").increment(1);
                        metrics::counter!("steve_goal_step_state_total", "state" => "stuck")
                            .increment(1);
                        format!("step_stale:{step_id}")
                    } else {
                        format!("time_due:{step_id}")
                    };
                    queue_coalesced_tick(
                        w,
                        ws,
                        &goal_id,
                        &step.owner,
                        &trigger,
                        now,
                        self.coalesce_ms,
                        &format!("alarm `{}` for `{}`", fired.kind, step.fields.text),
                    )?;
                }
            }
            "goal_tick" => {
                for line in fired.lines {
                    let Some(goal_id) = line.subject.strip_prefix("goal_tick:") else {
                        continue;
                    };
                    if let Some(tick) = GoalPendingTicks(w).take(ws, goal_id)? {
                        let bucket = tick_trigger_bucket(&tick.triggers);
                        metrics::counter!("steve_goal_tick_total", "trigger" => bucket)
                            .increment(1);
                        record_goal_log(
                            w,
                            ws,
                            &tick.goal_id,
                            "system:goal_tick",
                            "goal_tick",
                            &format!("planning turn queued ({})", tick.triggers.join(", ")),
                            now,
                        )?;
                        dispatches.push((
                            tick.workspace_id,
                            tick.owner,
                            tick.goal_id,
                            tick.triggers,
                        ));
                    }
                }
            }
            other => {
                return Err(steve_store::outbox::ConsumeError::Reject(format!(
                    "unexpected goal alarm kind `{other}`"
                )));
            }
        }

        if dispatches.is_empty() {
            return Ok(Applied::noted(format!("alarm:{}", fired.kind)));
        }

        let sink = self.sink.clone();
        let count = dispatches.len();
        Ok(Applied::then(format!("ticks:{count}"), move || {
            for (ws, owner, goal_id, triggers) in dispatches {
                if let Err(err) = sink.enqueue_goal_tick(&ws, &owner, &goal_id, &triggers, now) {
                    tracing::warn!(ws, goal_id, error = %err, "failed to enqueue goal_tick turn");
                }
            }
        }))
    }
}

/// Deterministic helper for tests and replay harnesses: claims due coalesced planning ticks at `now`
/// and sends each through `sink` (without needing wall-clock sleeps).
pub fn flush_due_ticks(
    store: &Store,
    sink: &dyn GoalTickSink,
    now: i64,
) -> Result<usize, StoreError> {
    let taken = store.write(|w| {
        let due = GoalPendingTicks(w).due(now, 100)?;
        let mut out = Vec::with_capacity(due.len());
        for tick in due {
            if let Some(t) = GoalPendingTicks(w).take(&tick.workspace_id, &tick.goal_id)? {
                let bucket = tick_trigger_bucket(&t.triggers);
                metrics::counter!("steve_goal_tick_total", "trigger" => bucket).increment(1);
                record_goal_log(
                    w,
                    &t.workspace_id,
                    &t.goal_id,
                    "system:goal_tick",
                    "goal_tick",
                    &format!("planning turn queued ({})", t.triggers.join(", ")),
                    now,
                )?;
                out.push(t);
            }
        }
        Ok::<_, StoreError>(out)
    })?;
    let count = taken.len();
    for tick in taken {
        sink.enqueue_goal_tick(
            &tick.workspace_id,
            &tick.owner,
            &tick.goal_id,
            &tick.triggers,
            now,
        )
        .map_err(StoreError::Hook)?;
    }
    Ok(count)
}
