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
    Alarms, Decision, DecisionRows, ItemReads, R, Read, Store, StoreError, UserRows, Views, W,
    decision_repo, parties, thread,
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
    pub items: Vec<steve_types::view::ItemView>,
    pub decisions: Vec<Decision>,
    pub party_replied: BTreeMap<String, bool>,
    pub party_names: BTreeMap<String, String>,
    pub last_wait_since: Option<i64>,
}

fn is_owner_blocking_decision_kind(kind: &str) -> bool {
    matches!(
        kind,
        "accept" | "approve" | "ask" | "propose" | "confirm" | "choose"
    )
}

fn decision_choice_is_rejection(d: &Decision) -> bool {
    let Some(choice) = d.result.get("choice").and_then(Value::as_str) else {
        return false;
    };
    matches!(
        choice,
        "no" | "reject" | "dismiss" | "deny" | "cancel" | "discard"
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
    // 1. Explicit persisted terminal states take priority so dropped/done steps stay terminal.
    match step.todo.state.as_str() {
        "dropped" => return StepState::Cancelled,
        "done" => return StepState::Done,
        _ => {}
    }

    // 2. Open decision cards on waits or open linked items need the owner first.
    if links
        .decisions
        .iter()
        .any(|d| d.status == DecisionStatus::Open && is_owner_blocking_decision_kind(&d.kind))
    {
        return StepState::NeedsOwner;
    }
    if links.items.iter().any(|item| {
        !matches!(item.state, ItemState::Closed { .. }) && item.waits.contains(&ItemWait::Decision)
    }) {
        return StepState::NeedsOwner;
    }

    // 3. Failed/paused items or expired/superseded decisions surface as Stuck.
    if links.items.iter().any(|item| {
        matches!(
            &item.state,
            ItemState::Closed {
                outcome: ItemOutcome::Failed,
                ..
            } | ItemState::Paused
        )
    }) || links.decisions.iter().any(|d| {
        matches!(
            d.status,
            DecisionStatus::Expired | DecisionStatus::Superseded
        )
    }) {
        return StepState::Stuck;
    }

    // 4. Rejected decision settles the step as Cancelled.
    if links
        .decisions
        .iter()
        .any(|d| d.status == DecisionStatus::Resolved && decision_choice_is_rejection(d))
    {
        return StepState::Cancelled;
    }

    let stale_after = stale_after_ms.max(MIN_STALE_WINDOW_MS);
    let due_time_max = step
        .waits
        .iter()
        .filter(|w| w.kind == "time")
        .filter_map(|w| w.r#ref.parse::<i64>().ok())
        .filter(|&until| until <= now)
        .max();
    let last_change = std::iter::once(Some(step.todo.updated))
        .chain(links.items.iter().map(|i| Some(i.updated.0)))
        .chain([links.last_wait_since, due_time_max])
        .flatten()
        .max()
        .unwrap_or(step.todo.updated);

    // 5. Open linked items drive Waiting / Running / Stuck (when stale).
    let open_items: Vec<&steve_types::view::ItemView> = links
        .items
        .iter()
        .filter(|i| !matches!(i.state, ItemState::Closed { .. }))
        .collect();
    if !open_items.is_empty() {
        if now.saturating_sub(last_change) >= stale_after {
            return StepState::Stuck;
        }
        return if open_items.iter().any(|i| item_is_waiting(i)) {
            StepState::Waiting
        } else {
            StepState::Running
        };
    }

    // 6. Durable `time` and `party` wait conditions evaluated across all waits.
    let mut earliest_future_time: Option<i64> = None;
    let mut has_due_active_time = false;
    for w in step.waits {
        if w.kind == "time"
            && let Ok(until) = w.r#ref.parse::<i64>()
        {
            if until > now {
                earliest_future_time =
                    Some(earliest_future_time.map_or(until, |cur| cur.min(until)));
            } else if now.saturating_sub(until) >= stale_after {
                return StepState::Stuck;
            } else {
                has_due_active_time = true;
            }
        }
    }

    let mut first_unanswered_party: Option<PartyId> = None;
    let mut has_active_party_reply = false;
    for w in step.waits {
        if w.kind == "party" {
            let replied = links.party_replied.get(&w.r#ref).copied().unwrap_or(false);
            if !replied {
                if now.saturating_sub(w.since) >= stale_after {
                    return StepState::Stuck;
                }
                if first_unanswered_party.is_none() {
                    first_unanswered_party = Some(PartyId::from(w.r#ref.as_str()));
                }
            } else if now.saturating_sub(last_change) >= stale_after {
                return StepState::Stuck;
            } else {
                has_active_party_reply = true;
            }
        }
    }

    if let Some(until) = earliest_future_time {
        return StepState::WaitingUntil(until);
    }
    if let Some(party) = first_unanswered_party {
        return StepState::WaitingOn(party);
    }
    if has_due_active_time || has_active_party_reply {
        return StepState::Running;
    }

    // 7. Terminal linked items & approved settled decisions complete/cancel once all links settled.
    if !links.items.is_empty() || !links.decisions.is_empty() {
        if links.items.iter().any(|i| {
            matches!(
                i.state,
                ItemState::Closed {
                    outcome: ItemOutcome::Cancelled,
                    ..
                }
            )
        }) {
            return StepState::Cancelled;
        }
        let all_items_finished = links.items.iter().all(|i| {
            matches!(
                i.state,
                ItemState::Closed {
                    outcome: ItemOutcome::Finished,
                    ..
                }
            )
        });
        let all_decisions_approved = links
            .decisions
            .iter()
            .all(|d| d.status == DecisionStatus::Resolved && !decision_choice_is_rejection(d));
        if all_items_finished && all_decisions_approved {
            return StepState::Done;
        }
    }

    // 8. Nothing linked yet.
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

    let mut item_ids: Vec<String> = Vec::new();
    let mut push_item = |id: &str| {
        if !id.is_empty() && !item_ids.iter().any(|existing| existing == id) {
            item_ids.push(id.to_owned());
        }
    };
    if let Some(ref item_id) = step.item_id {
        push_item(item_id);
    }
    for w in waits {
        if w.kind == "item" {
            push_item(&w.r#ref);
        }
    }
    if !item_ids.is_empty() {
        let fetched = c.item_views().of(ws, &item_ids)?;
        let by_id: BTreeMap<String, steve_types::view::ItemView> = fetched
            .into_iter()
            .map(|it| (it.id.as_str().to_owned(), it))
            .collect();
        for id in &item_ids {
            if let Some(it) = by_id.get(id) {
                links.items.push(it.clone());
            }
        }
    }

    let mut seen_decs: BTreeSet<String> = BTreeSet::new();
    for w in waits {
        if w.kind == "decision"
            && seen_decs.insert(w.r#ref.clone())
            && let Some(dec) = DecisionRows(c).get(&w.r#ref)?
            && dec.workspace_id == ws
        {
            links.decisions.push(dec);
        }
    }
    for item_id in &item_ids {
        for dec in decision_repo::open_item_decisions(c, item_id)? {
            if dec.workspace_id == ws
                && is_owner_blocking_decision_kind(&dec.kind)
                && seen_decs.insert(dec.id.clone())
            {
                links.decisions.push(dec);
            }
        }
    }

    for w in waits {
        if w.kind == "party" {
            let replied = Todos(c).has_party_reply_since(ws, &w.r#ref, w.since)?;
            links
                .party_replied
                .entry(w.r#ref.clone())
                .and_modify(|prev| *prev &= replied)
                .or_insert(replied);
            if !links.party_names.contains_key(&w.r#ref)
                && let Some(name) = parties::Parties::new(c).name(&w.r#ref)?
            {
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    links
                        .party_names
                        .insert(w.r#ref.clone(), trimmed.to_owned());
                }
            }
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
                    .items
                    .iter()
                    .find(|it| it.id.as_str() == id.as_str())
                    .map(|it| it.title.clone()),
                StepWait::Decision(id) => links
                    .decisions
                    .iter()
                    .find(|d| d.id.as_str() == id.as_str())
                    .map(|d| d.question.clone()),
                StepWait::Party(id) => links.party_names.get(id.as_str()).cloned(),
                StepWait::Time(_) => None,
                StepWait::Source(src) => Some(match src.as_ref() {
                    steve_types::SourceRef::GithubRepo {
                        repo_full_name,
                        event_type,
                        ..
                    } => format!("{repo_full_name} ({event_type})"),
                    steve_types::SourceRef::ChannelSpace {
                        adapter, space_id, ..
                    } => format!("{adapter}:{space_id}"),
                    steve_types::SourceRef::MailFolder {
                        adapter,
                        folder_ext_id,
                        ..
                    } => format!("{adapter}:{folder_ext_id}"),
                    steve_types::SourceRef::FlowSource { source, .. } => source.clone(),
                }),
            };
            Some(StepWaitRow {
                wait: parsed,
                since: w.since,
                label,
            })
        })
        .collect()
}

fn done_via_for_step(step: &Todo, links: &StepLinks, state: &StepState) -> Option<String> {
    if *state != StepState::Done {
        return None;
    }
    if step.writer.starts_with("rule:") {
        Some(step.writer.clone())
    } else if !links.items.is_empty() || step.item_id.is_some() {
        Some("rule:item".into())
    } else if !links.decisions.is_empty() {
        Some("rule:decision".into())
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
        let primary_item = links
            .items
            .iter()
            .find(|it| !matches!(it.state, ItemState::Closed { .. }))
            .or_else(|| links.items.first());
        let item_id = primary_item
            .map(|it| it.id.as_str().to_owned())
            .or_else(|| step.item_id.clone())
            .or_else(|| {
                waits
                    .iter()
                    .find(|w| w.kind == "item")
                    .map(|w| w.r#ref.clone())
            });
        let decision_id = links
            .decisions
            .iter()
            .find(|d| d.status == DecisionStatus::Open && is_owner_blocking_decision_kind(&d.kind))
            .or_else(|| links.decisions.first())
            .map(|d| d.id.clone());
        previews.push(GoalStepPreview {
            id: step.id.clone(),
            text: step.fields.text.clone(),
            item_title: primary_item.map(|it| it.title.clone()),
            item_id,
            decision_id,
            waits: waits_to_rows(waits, &links),
            updated_at: step.updated,
            done_via: done_via_for_step(step, &links, &derived),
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

fn trigger_label(trigger: &str) -> String {
    let kind = trigger.split(':').next().unwrap_or(trigger).trim();
    match kind {
        "step_done" => steve_i18n::t!("digest.goal_log.trigger.step_done"),
        "step_cancelled" => steve_i18n::t!("digest.goal_log.trigger.step_cancelled"),
        "step_stuck" => steve_i18n::t!("digest.goal_log.trigger.step_stuck"),
        "step_stale" | "goal_stale" => steve_i18n::t!("digest.goal_log.trigger.step_stale"),
        "time_due" | "goal_time" => steve_i18n::t!("digest.goal_log.trigger.time_due"),
        "decision_settled" => steve_i18n::t!("digest.goal_log.trigger.decision_settled"),
        "party_replied" => steve_i18n::t!("digest.goal_log.trigger.party_replied"),
        "all_steps_terminal" => steve_i18n::t!("digest.goal_log.trigger.all_steps_terminal"),
        _ => steve_i18n::t!("digest.goal_log.trigger.other"),
    }
}

fn format_trigger_reasons(triggers: &[String]) -> String {
    let mut seen: Vec<String> = Vec::new();
    for tr in triggers {
        let label = trigger_label(tr);
        if !seen.iter().any(|s| s == &label) {
            seen.push(label);
        }
        if seen.len() >= 3 {
            break;
        }
    }
    if seen.is_empty() {
        seen.push(steve_i18n::t!("digest.goal_log.trigger.other"));
    }
    seen.join(", ")
}

fn log_actor_label(
    c: &mut R<'_>,
    writer: &str,
    goal_owner: Option<&str>,
) -> Result<String, StoreError> {
    if writer.starts_with("rule:") {
        return Ok(steve_i18n::t!("digest.goal_log.actor.rule"));
    }
    if writer.starts_with("system:") || matches!(writer, "steve" | "agent") {
        return Ok("Steve".into());
    }
    if writer == "you" || goal_owner.is_some_and(|o| o == writer) {
        return Ok(steve_i18n::t!("digest.goal_log.actor.you"));
    }
    if let Some(name) = UserRows(c).name(writer)? {
        let trimmed = name.trim();
        if !trimmed.is_empty() && trimmed != writer {
            return Ok(trimmed.to_owned());
        }
    }
    Ok(steve_i18n::t!("digest.goal_log.actor.member"))
}

fn via_reason_label(via: &str, new_state: &str) -> Option<String> {
    match via {
        "rule:item" => Some(if new_state == "dropped" {
            steve_i18n::t!("digest.goal_log.via.item_cancelled")
        } else {
            steve_i18n::t!("digest.goal_log.via.item_done")
        }),
        "rule:decision" => Some(if new_state == "dropped" {
            steve_i18n::t!("digest.goal_log.via.decision_rejected")
        } else {
            steve_i18n::t!("digest.goal_log.via.decision")
        }),
        _ => None,
    }
}

fn summarize_change(ch: &Change, goal_id: &str, step_texts: &BTreeMap<String, String>) -> String {
    let step_name = || -> String {
        ch.after
            .get("step_text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                ch.after
                    .get("fields")
                    .and_then(|f| f.get("text"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .or_else(|| step_texts.get(&ch.target).cloned())
            .unwrap_or_else(|| steve_i18n::t!("digest.noun.todo"))
    };

    match ch.op.as_str() {
        "todo" => {
            if ch.target == goal_id {
                steve_i18n::t!("digest.goal_log.goal_created")
            } else {
                steve_i18n::t!("digest.goal_log.step_created", step = step_name())
            }
        }
        "todo_edit" => {
            if ch.target == goal_id {
                steve_i18n::t!("digest.goal_log.goal_updated")
            } else {
                steve_i18n::t!("digest.goal_log.step_updated", step = step_name())
            }
        }
        "todo_state" => {
            let state = ch
                .after
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("done");
            let via = ch.after.get("via").and_then(Value::as_str).unwrap_or("");
            if ch.target == goal_id {
                match state {
                    "done" => steve_i18n::t!("digest.goal_log.goal_state.done"),
                    "dropped" => steve_i18n::t!("digest.goal_log.goal_state.dropped"),
                    _ => steve_i18n::t!("digest.goal_log.goal_state.open"),
                }
            } else {
                let s = step_name();
                let reason = via_reason_label(via, state);
                match (state, reason) {
                    ("done", Some(v)) => {
                        steve_i18n::t!("digest.goal_log.step_state.done_via", step = s, via = v)
                    }
                    ("done", None) => steve_i18n::t!("digest.goal_log.step_state.done", step = s),
                    ("dropped", Some(v)) => {
                        steve_i18n::t!("digest.goal_log.step_state.dropped_via", step = s, via = v)
                    }
                    ("dropped", None) => {
                        steve_i18n::t!("digest.goal_log.step_state.dropped", step = s)
                    }
                    _ => steve_i18n::t!("digest.goal_log.step_state.open", step = s),
                }
            }
        }
        "goal_wake" => {
            let event = ch.after.get("event").and_then(Value::as_str).unwrap_or("");
            match event {
                "proposal_accepted" => steve_i18n::t!("digest.goal_log.event.proposal_accepted"),
                "needs_owner" => {
                    steve_i18n::t!("digest.goal_log.event.needs_owner", step = step_name())
                }
                "step_stale" => {
                    steve_i18n::t!("digest.goal_log.event.step_stale", step = step_name())
                }
                "time_due" => {
                    steve_i18n::t!("digest.goal_log.event.time_due", step = step_name())
                }
                "wake_queued" | "tick_queued" => {
                    let triggers: Vec<String> = ch
                        .after
                        .get("triggers")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .or_else(|| {
                            ch.after
                                .get("trigger")
                                .and_then(Value::as_str)
                                .map(|s| vec![s.to_owned()])
                        })
                        .unwrap_or_default();
                    let reasons = format_trigger_reasons(&triggers);
                    if event == "tick_queued" {
                        steve_i18n::t!("digest.goal_log.event.tick_queued", reasons = reasons)
                    } else {
                        steve_i18n::t!("digest.goal_log.event.wake_queued", reasons = reasons)
                    }
                }
                _ => {
                    let trig = ch
                        .after
                        .get("trigger")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if trig == "needs_owner" {
                        steve_i18n::t!("digest.goal_log.event.needs_owner", step = step_name())
                    } else if trig == "goal_tick" {
                        let reasons = trigger_label("other");
                        steve_i18n::t!("digest.goal_log.event.tick_queued", reasons = reasons)
                    } else if !trig.is_empty() {
                        let reasons = trigger_label(trig);
                        steve_i18n::t!("digest.goal_log.event.wake_queued", reasons = reasons)
                    } else {
                        steve_i18n::t!("digest.goal_log.trigger.other")
                    }
                }
            }
        }
        _ => steve_i18n::t!("digest.goal_log.trigger.other"),
    }
}

/// Chronological wake-up and state-change audit log for `goal_id` and its steps.
pub fn goal_log(c: &mut R<'_>, ws: &str, goal_id: &str) -> Result<Vec<GoalLogEntry>, StoreError> {
    let goal = Todos(c).get(ws, goal_id)?;
    let goal_owner = goal.as_ref().map(|g| g.owner.clone());
    let steps = Todos(c).steve_steps_of_goal(ws, goal_id)?;
    let mut step_texts: BTreeMap<String, String> = BTreeMap::new();
    let mut targets = Vec::with_capacity(1 + steps.len());
    targets.push(goal_id.to_owned());
    for s in steps {
        step_texts.insert(s.id.clone(), s.fields.text.clone());
        targets.push(s.id);
    }
    let mut rows = c
        .digest_changes()
        .for_targets(ws, &targets, GOAL_LOG_LIMIT)?;
    rows.reverse();
    let mut out = Vec::with_capacity(rows.len());
    for ch in rows {
        let actor = log_actor_label(c, &ch.writer, goal_owner.as_deref())?;
        let summary = summarize_change(&ch, goal_id, &step_texts);
        out.push(GoalLogEntry {
            summary,
            id: ch.id,
            at: ch.created,
            target_id: ch.target,
            kind: ch.op,
            actor,
        });
    }
    Ok(out)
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

fn is_open_steve_goal(c: &mut impl Read, ws: &str, goal_id: &str) -> Result<bool, StoreError> {
    Ok(Todos(c).get(ws, goal_id)?.is_some_and(|g| {
        g.state == "open"
            && g.fields.kind == "goal"
            && g.fields.assignee == TodoAssignee::Steve.as_str()
    }))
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
        if step.fields.assignee != TodoAssignee::Steve.as_str() || step.state != "open" {
            return Ok(Vec::new());
        }
        let Some(parent_id) = step.fields.parent.as_deref() else {
            return Ok(Vec::new());
        };
        if !is_open_steve_goal(c, ws, parent_id)? {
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
        let mut max_time_wait: Option<i64> = None;
        for w in &waits {
            if w.kind == "time"
                && let Ok(t) = w.r#ref.parse::<i64>()
            {
                max_time_wait = Some(max_time_wait.map_or(t, |cur| cur.max(t)));
                wants.push(Want {
                    owner: step.owner.clone(),
                    kind: "goal_time",
                    planned_for: t,
                    fire_at: t.max(now),
                    stale_at: None,
                });
            }
        }

        let has_watch = !links.items.is_empty() || !waits.is_empty();
        if has_watch {
            let base = std::iter::once(Some(step.updated))
                .chain(links.items.iter().map(|i| Some(i.updated.0)))
                .chain([links.last_wait_since, max_time_wait])
                .flatten()
                .max()
                .unwrap_or(step.updated);
            let stale_at = base + stale_after_ms;
            wants.push(Want {
                owner: step.owner,
                kind: "goal_stale",
                planned_for: stale_at,
                fire_at: stale_at.max(now),
                stale_at: None,
            });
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
        let Some(parent_id) = step.fields.parent.as_deref() else {
            return Ok(None);
        };
        if !is_open_steve_goal(c, ws, parent_id)? {
            return Ok(None);
        }
        Ok(Some(AlarmLine {
            subject: format!("{STEP_ALARM_FAMILY}:{id}"),
            text: step.fields.text,
            detail: None,
            link: None,
            planned_for: None,
        }))
    }

    fn line_at(
        &self,
        c: &mut W<'_>,
        ws: &str,
        id: &str,
        kind: &str,
        now: i64,
    ) -> FlowResult<Option<AlarmLine>> {
        let Some(line) = self.line(c, ws, id, kind)? else {
            return Ok(None);
        };
        let Some(step) = Todos(c).get(ws, id)? else {
            return Ok(None);
        };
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
        match kind {
            "goal_stale" if derived != StepState::Stuck => return Ok(None),
            "goal_time" if derived.is_terminal() || derived == StepState::NeedsOwner => {
                return Ok(None);
            }
            _ => {}
        }
        Ok(Some(line))
    }
}

pub struct GoalTickAlarms;

impl AlarmSource for GoalTickAlarms {
    fn family(&self) -> &'static str {
        TICK_ALARM_FAMILY
    }

    fn plan(&self, c: &mut W<'_>, ws: &str, id: &str, now: i64) -> FlowResult<Vec<Want>> {
        let Some(tick) = GoalPendingTicks(c).get(ws, id)? else {
            return Ok(Vec::new());
        };
        if !is_open_steve_goal(c, ws, &tick.goal_id)? {
            return Ok(Vec::new());
        }
        Ok(vec![Want {
            owner: tick.owner,
            kind: "goal_tick",
            planned_for: tick.first_at,
            // Clamp overdue ticks so restarts beyond `PAST_GRACE_MS` still schedule cleanly.
            fire_at: tick.fire_at.max(now),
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
        let Some(goal) = Todos(c).get(ws, &tick.goal_id)? else {
            return Ok(None);
        };
        if goal.state != "open"
            || goal.fields.kind != "goal"
            || goal.fields.assignee != TodoAssignee::Steve.as_str()
        {
            return Ok(None);
        }
        Ok(Some(AlarmLine {
            subject: format!("{TICK_ALARM_FAMILY}:{id}"),
            text: goal.fields.text,
            detail: None,
            link: None,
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
        if proposal.owner != cx.actor {
            return Err(ApiError::forbidden(
                "only the goal proposal owner can answer this card",
            ));
        }
        if proposal.state != "open" {
            return Err(ApiError::conflict(steve_i18n::t!(
                "digest.todo.goal_proposal_already_handled"
            )));
        }

        let accept = matches!(cx.choice, "accept" | "yes" | "allow");
        let reject = matches!(cx.choice, "dismiss" | "reject" | "no" | "deny");
        if !accept && !reject {
            return Err(ApiError::invalid("choice"));
        }

        let now = steve_store::now();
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
                    writer: "steve",
                    ..todo::NewTodo::with_origin(steve_types::TodoOrigin::requested_agent())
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
                    "event": "proposal_accepted",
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

/// Wakes the workspace worker after a silent `TurnCause::GoalTick` planning turn is enqueued
/// inside the store write transaction (`layering.rs`).
pub trait GoalTickSink: Send + Sync {
    fn wake_goal_tick(&self, ws: &str);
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
            "step_text": step.fields.text,
            "via": rule_writer,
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
    after: &Value,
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
        after,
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
    triggers: &[String],
    now: i64,
    coalesce_ms: i64,
) -> Result<(), StoreError> {
    let coalesced = GoalPendingTicks(w).upsert_coalesced_many(
        ws,
        goal_id,
        owner,
        triggers,
        now,
        coalesce_ms,
    )?;
    if coalesced {
        metrics::counter!("steve_goal_tick_coalesced_total").increment(1);
    }
    let trigger_kinds: Vec<String> = triggers
        .iter()
        .map(|t| t.split(':').next().unwrap_or(t).to_owned())
        .collect();
    record_goal_log(
        w,
        ws,
        goal_id,
        "system:goal_watch",
        &json!({
            "goal": goal_id,
            "event": "wake_queued",
            "triggers": trigger_kinds,
        }),
        now,
    )?;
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
            GoalWatchEvent::SourceChanged { source_ref, .. } => {
                Todos(w).steps_watching_source(ws, source_ref)?
            }
        };

        let mut seen = BTreeSet::new();
        let mut wake_goals: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
        let mut observed_goals: BTreeMap<String, (String, String)> = BTreeMap::new();

        for step in raw_steps {
            if step.state != "open" || !seen.insert(step.id.clone()) {
                continue;
            }
            let Some(goal_id) = goal_id_of_step(&step).map(str::to_owned) else {
                continue;
            };
            if !is_open_steve_goal(w, ws, &goal_id)? {
                continue;
            }
            Alarms(w).mark(ws, &format!("{STEP_ALARM_FAMILY}:{}", step.id))?;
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
                GoalWatchEvent::ItemChanged { .. } => {
                    if derived == StepState::Done && step.state == "open" {
                        record_step_rule_close(w, ws, &step, &goal_id, "done", "rule:item", now)?;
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
                GoalWatchEvent::DecisionOpened { .. } => {
                    record_goal_log(
                        w,
                        ws,
                        &goal_id,
                        "system:goal_watch",
                        &json!({
                            "goal": goal_id,
                            "event": "needs_owner",
                            "step_text": step.fields.text,
                        }),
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
                            now,
                        )?;
                        wake_goals
                            .entry(goal_id.clone())
                            .or_insert_with(|| (step.owner.clone(), Vec::new()))
                            .1
                            .push(format!("decision_settled:{}", step.id));
                    } else if derived == StepState::Cancelled && step.state == "open" {
                        record_step_rule_close(
                            w,
                            ws,
                            &step,
                            &goal_id,
                            "dropped",
                            "rule:decision",
                            now,
                        )?;
                        wake_goals
                            .entry(goal_id.clone())
                            .or_insert_with(|| (step.owner.clone(), Vec::new()))
                            .1
                            .push(format!("step_cancelled:{}", step.id));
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
                GoalWatchEvent::SourceChanged {
                    candidate_type,
                    upstream_state,
                    ..
                } => {
                    wake_goals
                        .entry(goal_id.clone())
                        .or_insert_with(|| (step.owner.clone(), Vec::new()))
                        .1
                        .push(format!("source_changed:{candidate_type}:{upstream_state}"));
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
            queue_coalesced_tick(w, ws, &goal_id, &owner, &triggers, now, self.coalesce_ms)?;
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
        let mut wake_workspaces: BTreeSet<String> = BTreeSet::new();
        let mut dispatched = 0usize;

        match fired.kind.as_str() {
            "goal_stale" | "goal_time" => {
                for line in fired.lines {
                    let Some(step_id) = line.subject.strip_prefix("goal_step:") else {
                        continue;
                    };
                    let Some(step) = Todos(w).get(ws, step_id)? else {
                        continue;
                    };
                    if step.state != "open" || step.fields.assignee != TodoAssignee::Steve.as_str()
                    {
                        continue;
                    }
                    let Some(goal_id) = goal_id_of_step(&step).map(str::to_owned) else {
                        continue;
                    };
                    if !is_open_steve_goal(w, ws, &goal_id)? {
                        continue;
                    }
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
                    if fired.kind == "goal_stale" && derived != StepState::Stuck {
                        continue;
                    }
                    if fired.kind == "goal_time"
                        && (derived.is_terminal() || derived == StepState::NeedsOwner)
                    {
                        continue;
                    }

                    let (trigger, event_name) = if fired.kind == "goal_stale" {
                        metrics::counter!("steve_goal_step_stale_total").increment(1);
                        metrics::counter!("steve_goal_step_state_total", "state" => "stuck")
                            .increment(1);
                        (format!("step_stale:{step_id}"), "step_stale")
                    } else {
                        (format!("time_due:{step_id}"), "time_due")
                    };
                    let triggers = [trigger];
                    let coalesced = GoalPendingTicks(w).upsert_coalesced_many(
                        ws,
                        &goal_id,
                        &step.owner,
                        &triggers,
                        now,
                        self.coalesce_ms,
                    )?;
                    if coalesced {
                        metrics::counter!("steve_goal_tick_coalesced_total").increment(1);
                    }
                    record_goal_log(
                        w,
                        ws,
                        &goal_id,
                        "system:goal_watch",
                        &json!({
                            "goal": goal_id,
                            "event": event_name,
                            "step_text": step.fields.text,
                        }),
                        now,
                    )?;
                }
            }
            "goal_tick" => {
                for line in fired.lines {
                    let Some(goal_id) = line.subject.strip_prefix("goal_tick:") else {
                        continue;
                    };
                    let Some(tick) = GoalPendingTicks(w).take(ws, goal_id)? else {
                        continue;
                    };
                    if !is_open_steve_goal(w, ws, &tick.goal_id)? {
                        continue;
                    }
                    let bucket = tick_trigger_bucket(&tick.triggers);
                    metrics::counter!("steve_goal_tick_total", "trigger" => bucket).increment(1);
                    let trigger_kinds: Vec<String> = tick
                        .triggers
                        .iter()
                        .map(|t| t.split(':').next().unwrap_or(t).to_owned())
                        .collect();
                    let payload = json!({
                        "goal_id": tick.goal_id,
                        "triggers": tick.triggers,
                    })
                    .to_string();
                    thread::enqueue_goal_tick_task(
                        w,
                        ws,
                        &tick.owner,
                        &tick.goal_id,
                        &payload,
                        now,
                    )?;
                    record_goal_log(
                        w,
                        ws,
                        &tick.goal_id,
                        "system:goal_tick",
                        &json!({
                            "goal": tick.goal_id,
                            "event": "tick_queued",
                            "triggers": trigger_kinds,
                        }),
                        now,
                    )?;
                    wake_workspaces.insert(tick.workspace_id);
                    dispatched += 1;
                }
            }
            other => {
                return Err(steve_store::outbox::ConsumeError::Reject(format!(
                    "unexpected goal alarm kind `{other}`"
                )));
            }
        }

        if wake_workspaces.is_empty() {
            return Ok(Applied::noted(format!("alarm:{}", fired.kind)));
        }

        let sink = self.sink.clone();
        Ok(Applied::then(format!("ticks:{dispatched}"), move || {
            for ws in wake_workspaces {
                sink.wake_goal_tick(&ws);
            }
        }))
    }
}

/// Deterministic helper for tests and replay harnesses: claims due coalesced planning ticks at `now`,
/// atomically enqueues them in the same write transaction, and wakes each workspace afterwards.
pub fn flush_due_ticks(
    store: &Store,
    sink: &dyn GoalTickSink,
    now: i64,
) -> Result<usize, StoreError> {
    let (workspaces, dispatched) = store.write(|w| {
        let due = GoalPendingTicks(w).due(now, 100)?;
        let mut wake = BTreeSet::new();
        let mut dispatched = 0usize;
        for tick in due {
            if let Some(t) = GoalPendingTicks(w).take(&tick.workspace_id, &tick.goal_id)? {
                if !is_open_steve_goal(w, &t.workspace_id, &t.goal_id)? {
                    continue;
                }
                let bucket = tick_trigger_bucket(&t.triggers);
                metrics::counter!("steve_goal_tick_total", "trigger" => bucket).increment(1);
                let trigger_kinds: Vec<String> = t
                    .triggers
                    .iter()
                    .map(|tr| tr.split(':').next().unwrap_or(tr).to_owned())
                    .collect();
                let payload = json!({
                    "goal_id": t.goal_id,
                    "triggers": t.triggers,
                })
                .to_string();
                thread::enqueue_goal_tick_task(
                    w,
                    &t.workspace_id,
                    &t.owner,
                    &t.goal_id,
                    &payload,
                    now,
                )?;
                record_goal_log(
                    w,
                    &t.workspace_id,
                    &t.goal_id,
                    "system:goal_tick",
                    &json!({
                        "goal": t.goal_id,
                        "event": "tick_queued",
                        "triggers": trigger_kinds,
                    }),
                    now,
                )?;
                wake.insert(t.workspace_id);
                dispatched += 1;
            }
        }
        Ok::<_, StoreError>((wake, dispatched))
    })?;
    for ws in workspaces {
        sink.wake_goal_tick(&ws);
    }
    Ok(dispatched)
}
