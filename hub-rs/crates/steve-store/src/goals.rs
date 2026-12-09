//! Storage primitives for Steve's goals (`#1206`): conditional `goal.watch` outbox emitters,
//! discovered goal proposal ledger (`goal_proposals`), and 60 s coalesced planning ticks
//! (`goal_pending_ticks`).

use sea_query::{Expr, ExprTrait, Order, Query};
use serde::{Deserialize, Serialize};

use crate::contract::{Q, Row};
use crate::{Read, Result, W, outbox, uid};

/// Outbox topic carrying wake-up facts for steps/goals managed by Steve.
pub const GOAL_WATCH_TOPIC: &str = "goal.watch";

/// Internal alarm outbox topic routed directly to `GoalAlarmConsumer` (never surfaced as a user notification).
pub const GOAL_ALARM_TOPIC: &str = "goal.alarm";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GoalWatchEvent {
    ItemChanged {
        item_id: String,
    },
    DecisionOpened {
        decision_id: String,
        item_id: Option<String>,
    },
    DecisionSettled {
        decision_id: String,
        item_id: Option<String>,
    },
    PartyReplied {
        party_id: String,
        message_id: String,
    },
    SourceChanged {
        source_ref: String,
        candidate_type: String,
        upstream_state: String,
    },
}

fn has_steve_item_watch(w: &mut W<'_>, ws: &str, item_id: &str) -> Result<bool> {
    let direct = w
        .one(
            Query::select()
                .column(("t", "id"))
                .from_as("todos", "t")
                .join_as(
                    sea_query::JoinType::LeftJoin,
                    "todos",
                    "p",
                    Expr::col(("p", "id")).equals(("t", "parent_id")),
                )
                .and_where(Expr::col(("t", "workspace_id")).eq(ws))
                .and_where(Expr::col(("t", "assignee")).eq("steve"))
                .and_where(Expr::col(("t", "state")).eq("open"))
                .and_where(
                    Expr::col(("t", "parent_id"))
                        .is_null()
                        .or(Expr::col(("p", "state")).eq("open")),
                )
                .and_where(Expr::col(("t", "item_id")).eq(item_id))
                .limit(1),
            |_| Ok(()),
        )?
        .is_some();
    if direct {
        return Ok(true);
    }
    let via_wait = w
        .one(
            Query::select()
                .column(("tw", "todo_id"))
                .from_as("todo_waits", "tw")
                .join_as(
                    sea_query::JoinType::InnerJoin,
                    "todos",
                    "t",
                    Expr::col(("t", "id")).equals(("tw", "todo_id")),
                )
                .join_as(
                    sea_query::JoinType::LeftJoin,
                    "todos",
                    "p",
                    Expr::col(("p", "id")).equals(("t", "parent_id")),
                )
                .and_where(Expr::col(("t", "workspace_id")).eq(ws))
                .and_where(Expr::col(("t", "assignee")).eq("steve"))
                .and_where(Expr::col(("t", "state")).eq("open"))
                .and_where(
                    Expr::col(("t", "parent_id"))
                        .is_null()
                        .or(Expr::col(("p", "state")).eq("open")),
                )
                .and_where(Expr::col(("tw", "kind")).eq("item"))
                .and_where(Expr::col(("tw", "ref")).eq(item_id))
                .limit(1),
            |_| Ok(()),
        )?
        .is_some();
    if via_wait {
        return Ok(true);
    }
    let via_link = w
        .one(
            Query::select()
                .column(("l", "object_id"))
                .from_as("links", "l")
                .join_as(
                    sea_query::JoinType::InnerJoin,
                    "todos",
                    "t",
                    Expr::col(("t", "id")).equals(("l", "object_id")),
                )
                .join_as(
                    sea_query::JoinType::LeftJoin,
                    "todos",
                    "p",
                    Expr::col(("p", "id")).equals(("t", "parent_id")),
                )
                .and_where(Expr::col(("l", "workspace_id")).eq(ws))
                .and_where(Expr::col(("l", "subject_type")).eq("item"))
                .and_where(Expr::col(("l", "subject_id")).eq(item_id))
                .and_where(Expr::col(("l", "predicate")).eq("part_of"))
                .and_where(Expr::col(("l", "object_type")).eq("todo"))
                .and_where(Expr::col(("t", "assignee")).eq("steve"))
                .and_where(Expr::col(("t", "state")).eq("open"))
                .and_where(
                    Expr::col(("t", "parent_id"))
                        .is_null()
                        .or(Expr::col(("p", "state")).eq("open")),
                )
                .limit(1),
            |_| Ok(()),
        )?
        .is_some();
    Ok(via_link)
}

fn has_steve_decision_watch(
    w: &mut W<'_>,
    ws: &str,
    decision_id: &str,
    item_id: Option<&str>,
) -> Result<bool> {
    let direct = w
        .one(
            Query::select()
                .column(("tw", "todo_id"))
                .from_as("todo_waits", "tw")
                .join_as(
                    sea_query::JoinType::InnerJoin,
                    "todos",
                    "t",
                    Expr::col(("t", "id")).equals(("tw", "todo_id")),
                )
                .join_as(
                    sea_query::JoinType::LeftJoin,
                    "todos",
                    "p",
                    Expr::col(("p", "id")).equals(("t", "parent_id")),
                )
                .and_where(Expr::col(("t", "workspace_id")).eq(ws))
                .and_where(Expr::col(("t", "assignee")).eq("steve"))
                .and_where(Expr::col(("t", "state")).eq("open"))
                .and_where(
                    Expr::col(("t", "parent_id"))
                        .is_null()
                        .or(Expr::col(("p", "state")).eq("open")),
                )
                .and_where(Expr::col(("tw", "kind")).eq("decision"))
                .and_where(Expr::col(("tw", "ref")).eq(decision_id))
                .limit(1),
            |_| Ok(()),
        )?
        .is_some();
    if direct {
        return Ok(true);
    }
    if let Some(item_id) = item_id {
        return has_steve_item_watch(w, ws, item_id);
    }
    Ok(false)
}

fn has_steve_party_watch(w: &mut W<'_>, ws: &str, party_id: &str) -> Result<bool> {
    Ok(w.one(
        Query::select()
            .column(("tw", "todo_id"))
            .from_as("todo_waits", "tw")
            .join_as(
                sea_query::JoinType::InnerJoin,
                "todos",
                "t",
                Expr::col(("t", "id")).equals(("tw", "todo_id")),
            )
            .join_as(
                sea_query::JoinType::LeftJoin,
                "todos",
                "p",
                Expr::col(("p", "id")).equals(("t", "parent_id")),
            )
            .and_where(Expr::col(("t", "workspace_id")).eq(ws))
            .and_where(Expr::col(("t", "assignee")).eq("steve"))
            .and_where(Expr::col(("t", "state")).eq("open"))
            .and_where(
                Expr::col(("t", "parent_id"))
                    .is_null()
                    .or(Expr::col(("p", "state")).eq("open")),
            )
            .and_where(Expr::col(("tw", "kind")).eq("party"))
            .and_where(Expr::col(("tw", "ref")).eq(party_id))
            .limit(1),
        |_| Ok(()),
    )?
    .is_some())
}

/// Returns `true` when at least one open Steve goal step in `ws` has a `StepWait::Source`
/// matching `source_ref_json`.
pub fn has_steve_source_watch(w: &mut W<'_>, ws: &str, source_ref_json: &str) -> Result<bool> {
    Ok(w.one(
        Query::select()
            .column(("tw", "todo_id"))
            .from_as("todo_waits", "tw")
            .join_as(
                sea_query::JoinType::InnerJoin,
                "todos",
                "t",
                Expr::col(("t", "id")).equals(("tw", "todo_id")),
            )
            .join_as(
                sea_query::JoinType::LeftJoin,
                "todos",
                "p",
                Expr::col(("p", "id")).equals(("t", "parent_id")),
            )
            .and_where(Expr::col(("t", "workspace_id")).eq(ws))
            .and_where(Expr::col(("t", "assignee")).eq("steve"))
            .and_where(Expr::col(("t", "state")).eq("open"))
            .and_where(
                Expr::col(("t", "parent_id"))
                    .is_null()
                    .or(Expr::col(("p", "state")).eq("open")),
            )
            .and_where(Expr::col(("tw", "kind")).eq("source"))
            .and_where(Expr::col(("tw", "ref")).eq(source_ref_json))
            .limit(1),
        |_| Ok(()),
    )?
    .is_some())
}

/// Conditionally emits [`GoalWatchEvent::SourceChanged`] when an open Steve step waits on
/// `source_ref` (`StepWait::Source`).
pub fn maybe_emit_source_watch(
    w: &mut W<'_>,
    ws: &str,
    source_ref: &steve_types::SourceRef,
    candidate_type: &str,
    upstream_state: steve_types::UpstreamState,
) -> Result<bool> {
    let ref_json = serde_json::to_string(source_ref)?;
    if !has_steve_source_watch(w, ws, &ref_json)? {
        return Ok(false);
    }
    let payload = serde_json::to_value(GoalWatchEvent::SourceChanged {
        source_ref: ref_json,
        candidate_type: candidate_type.to_owned(),
        upstream_state: upstream_state.as_str().to_owned(),
    })?;
    outbox::append(w, ws, GOAL_WATCH_TOPIC, 1, &payload)?;
    Ok(true)
}

/// Conditionally emits a [`GoalWatchEvent::ItemChanged`] inside the caller's write transaction when
/// at least one Steve goal/step in `ws` references `item_id`.
pub fn maybe_emit_item_watch(w: &mut W<'_>, ws: &str, item_id: &str) -> Result<bool> {
    if !has_steve_item_watch(w, ws, item_id)? {
        return Ok(false);
    }
    let payload = serde_json::to_value(GoalWatchEvent::ItemChanged {
        item_id: item_id.to_owned(),
    })?;
    outbox::append(w, ws, GOAL_WATCH_TOPIC, 1, &payload)?;
    Ok(true)
}

/// Conditionally emits [`GoalWatchEvent::DecisionOpened`] or [`GoalWatchEvent::DecisionSettled`]
/// inside the caller's write transaction when a Steve step watches `decision_id` or `item_id`.
pub fn maybe_emit_decision_watch(
    w: &mut W<'_>,
    ws: &str,
    decision_id: &str,
    item_id: Option<&str>,
    opened: bool,
) -> Result<bool> {
    if !has_steve_decision_watch(w, ws, decision_id, item_id)? {
        return Ok(false);
    }
    let event = if opened {
        GoalWatchEvent::DecisionOpened {
            decision_id: decision_id.to_owned(),
            item_id: item_id.map(str::to_owned),
        }
    } else {
        GoalWatchEvent::DecisionSettled {
            decision_id: decision_id.to_owned(),
            item_id: item_id.map(str::to_owned),
        }
    };
    outbox::append(w, ws, GOAL_WATCH_TOPIC, 1, &serde_json::to_value(event)?)?;
    Ok(true)
}

/// Conditionally emits [`GoalWatchEvent::PartyReplied`] when an inbound channel message arrives
/// from `party_id` in `ws` and an open Steve step waits on that party.
pub fn maybe_emit_party_watch(
    w: &mut W<'_>,
    ws: &str,
    party_id: &str,
    message_id: &str,
) -> Result<bool> {
    if party_id.is_empty() || !has_steve_party_watch(w, ws, party_id)? {
        return Ok(false);
    }
    let payload = serde_json::to_value(GoalWatchEvent::PartyReplied {
        party_id: party_id.to_owned(),
        message_id: message_id.to_owned(),
    })?;
    outbox::append(w, ws, GOAL_WATCH_TOPIC, 1, &payload)?;
    Ok(true)
}

// ── Goal proposals ledger (`goal_proposals`) ──────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalProposalRow {
    pub id: String,
    pub workspace_id: String,
    pub owner: String,
    pub text: String,
    pub target_date: Option<String>,
    pub matter_id: Option<String>,
    pub reason: Option<String>,
    pub decision_id: Option<String>,
    pub goal_id: Option<String>,
    pub state: String,
    pub created: i64,
    pub updated: i64,
}

pub struct NewGoalProposal<'a> {
    pub ws: &'a str,
    pub owner: &'a str,
    pub text: &'a str,
    pub target_date: Option<&'a str>,
    pub matter_id: Option<&'a str>,
    pub reason: Option<&'a str>,
    pub now: i64,
}

const PROPOSAL_COLS: [&str; 12] = [
    "id",
    "workspace_id",
    "owner",
    "text",
    "target_date",
    "matter_id",
    "reason",
    "decision_id",
    "goal_id",
    "state",
    "created",
    "updated",
];

fn proposal_row(r: &Row<'_>) -> Result<GoalProposalRow> {
    Ok(GoalProposalRow {
        id: r.get(0)?,
        workspace_id: r.get(1)?,
        owner: r.get(2)?,
        text: r.get(3)?,
        target_date: r.get(4)?,
        matter_id: r.get(5)?,
        reason: r.get(6)?,
        decision_id: r.get(7)?,
        goal_id: r.get(8)?,
        state: r.get(9)?,
        created: r.get(10)?,
        updated: r.get(11)?,
    })
}

pub struct GoalProposals<'a, C>(pub &'a mut C);

impl<C: Read> GoalProposals<'_, C> {
    pub fn get(&mut self, id: &str) -> Result<Option<GoalProposalRow>> {
        self.0.one(
            Query::select()
                .columns(PROPOSAL_COLS)
                .from("goal_proposals")
                .and_where(Expr::col("id").eq(id)),
            proposal_row,
        )
    }

    pub fn by_decision(&mut self, decision_id: &str) -> Result<Option<GoalProposalRow>> {
        self.0.one(
            Query::select()
                .columns(PROPOSAL_COLS)
                .from("goal_proposals")
                .and_where(Expr::col("decision_id").eq(decision_id)),
            proposal_row,
        )
    }
}

impl GoalProposals<'_, W<'_>> {
    pub fn insert(&mut self, p: &NewGoalProposal<'_>) -> Result<String> {
        let id = uid("gp");
        self.0.exec(
            Query::insert()
                .into_table("goal_proposals")
                .columns([
                    "id",
                    "workspace_id",
                    "owner",
                    "text",
                    "target_date",
                    "matter_id",
                    "reason",
                    "state",
                    "created",
                    "updated",
                ])
                .values_panic([
                    id.as_str().into(),
                    p.ws.into(),
                    p.owner.into(),
                    p.text.into(),
                    p.target_date.into(),
                    p.matter_id.into(),
                    p.reason.into(),
                    "open".into(),
                    p.now.into(),
                    p.now.into(),
                ]),
        )?;
        Ok(id)
    }

    pub fn set_decision(&mut self, id: &str, decision_id: &str, now: i64) -> Result<()> {
        self.0.exec(
            Query::update()
                .table("goal_proposals")
                .value("decision_id", decision_id)
                .value("updated", now)
                .and_where(Expr::col("id").eq(id)),
        )?;
        Ok(())
    }

    pub fn mark_accepted(&mut self, id: &str, goal_id: &str, now: i64) -> Result<()> {
        self.0.exec(
            Query::update()
                .table("goal_proposals")
                .value("state", "accepted")
                .value("goal_id", goal_id)
                .value("updated", now)
                .and_where(Expr::col("id").eq(id)),
        )?;
        Ok(())
    }

    pub fn mark_rejected(&mut self, id: &str, now: i64) -> Result<()> {
        self.0.exec(
            Query::update()
                .table("goal_proposals")
                .value("state", "rejected")
                .value("updated", now)
                .and_where(Expr::col("id").eq(id)),
        )?;
        Ok(())
    }

    pub fn reopen(&mut self, id: &str, now: i64) -> Result<()> {
        self.0.exec(
            Query::update()
                .table("goal_proposals")
                .value("state", "open")
                .value("goal_id", None::<String>)
                .value("updated", now)
                .and_where(Expr::col("id").eq(id)),
        )?;
        Ok(())
    }
}

// ── Coalesced goal planning ticks (`goal_pending_ticks`) ──────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalPendingTick {
    pub workspace_id: String,
    pub goal_id: String,
    pub owner: String,
    pub fire_at: i64,
    pub triggers: Vec<String>,
    pub first_at: i64,
    pub updated_at: i64,
}

const TICK_COLS: [&str; 7] = [
    "workspace_id",
    "goal_id",
    "owner",
    "fire_at",
    "triggers_json",
    "first_at",
    "updated_at",
];

fn tick_row(r: &Row<'_>) -> Result<GoalPendingTick> {
    let raw: String = r.get(4)?;
    let triggers = serde_json::from_str::<Vec<String>>(&raw).unwrap_or_default();
    Ok(GoalPendingTick {
        workspace_id: r.get(0)?,
        goal_id: r.get(1)?,
        owner: r.get(2)?,
        fire_at: r.get(3)?,
        triggers,
        first_at: r.get(5)?,
        updated_at: r.get(6)?,
    })
}

pub struct GoalPendingTicks<'a, C>(pub &'a mut C);

impl<C: Read> GoalPendingTicks<'_, C> {
    pub fn get(&mut self, ws: &str, goal_id: &str) -> Result<Option<GoalPendingTick>> {
        self.0.one(
            Query::select()
                .columns(TICK_COLS)
                .from("goal_pending_ticks")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("goal_id").eq(goal_id)),
            tick_row,
        )
    }

    pub fn due(&mut self, now: i64, limit: usize) -> Result<Vec<GoalPendingTick>> {
        self.0.all(
            Query::select()
                .columns(TICK_COLS)
                .from("goal_pending_ticks")
                .and_where(Expr::col("fire_at").lte(now))
                .order_by("fire_at", Order::Asc)
                .order_by("goal_id", Order::Asc)
                .limit(limit.clamp(1, 500) as u64),
            tick_row,
        )
    }
}

/// Maximum number of coalesced wake triggers retained on one `goal_pending_ticks` row.
pub const MAX_COALESCED_TRIGGERS: usize = 32;

impl GoalPendingTicks<'_, W<'_>> {
    /// Queues or coalesces a single planning trigger for `goal_id`.
    pub fn upsert_coalesced(
        &mut self,
        ws: &str,
        goal_id: &str,
        owner: &str,
        trigger: &str,
        now: i64,
        coalesce_ms: i64,
    ) -> Result<bool> {
        let triggers = if trigger.trim().is_empty() {
            Vec::new()
        } else {
            vec![trigger.trim().to_owned()]
        };
        self.upsert_coalesced_many(ws, goal_id, owner, &triggers, now, coalesce_ms)
    }

    /// Queues or coalesces one or more planning triggers for `goal_id`, advancing any overdue
    /// `fire_at < now` so the tick alarm re-arms after downtime.
    pub fn upsert_coalesced_many(
        &mut self,
        ws: &str,
        goal_id: &str,
        owner: &str,
        triggers: &[String],
        now: i64,
        coalesce_ms: i64,
    ) -> Result<bool> {
        let mut clean_new: Vec<String> = Vec::new();
        for t in triggers {
            let trimmed = t.trim();
            if !trimmed.is_empty() && !clean_new.iter().any(|x| x == trimmed) {
                clean_new.push(trimmed.to_owned());
            }
        }
        if let Some(mut existing) = self.get(ws, goal_id)? {
            for t in clean_new {
                if existing.triggers.len() >= MAX_COALESCED_TRIGGERS {
                    break;
                }
                if !existing.triggers.iter().any(|x| x == &t) {
                    existing.triggers.push(t);
                }
            }
            let triggers_json = serde_json::to_string(&existing.triggers)?;
            let mut q = Query::update();
            q.table("goal_pending_ticks")
                .value("triggers_json", triggers_json)
                .value("updated_at", now)
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("goal_id").eq(goal_id));
            if existing.fire_at < now {
                q.value("fire_at", now);
            }
            self.0.exec(&q)?;
            return Ok(true);
        }
        clean_new.truncate(MAX_COALESCED_TRIGGERS);
        let triggers_json = serde_json::to_string(&clean_new)?;
        self.0.exec(
            Query::insert()
                .into_table("goal_pending_ticks")
                .columns(TICK_COLS)
                .values_panic([
                    ws.into(),
                    goal_id.into(),
                    owner.into(),
                    (now + coalesce_ms).into(),
                    triggers_json.into(),
                    now.into(),
                    now.into(),
                ]),
        )?;
        Ok(false)
    }

    pub fn take(&mut self, ws: &str, goal_id: &str) -> Result<Option<GoalPendingTick>> {
        let row = self.get(ws, goal_id)?;
        if row.is_some() {
            self.0.exec(
                Query::delete()
                    .from_table("goal_pending_ticks")
                    .and_where(Expr::col("workspace_id").eq(ws))
                    .and_where(Expr::col("goal_id").eq(goal_id)),
            )?;
        }
        Ok(row)
    }
}
