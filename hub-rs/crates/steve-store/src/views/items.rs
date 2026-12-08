//! Item views. The list reads item facts plus canonical Hub item classifications (wait flags,
//! pending project switch, and batch-hydrated release status); full child payloads live on their
//! own views.
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};

use sea_query::{Alias, Expr, ExprTrait, Order, Query, SelectStatement};
use serde::{Deserialize, Serialize};
use steve_types::{
    BotPlacement, CloseKind, ClosedBy, ItemOutcome, ItemParent, ItemPhase, ItemReleaseStatus,
    ItemSnooze, ItemState, ItemView, ItemWait, Millis, OperationBlocker, ReleaseOutcome,
    ReleaseTargetKind,
};

use super::{CHUNK, Page, page, read_ids};
use crate::contract::{Json, Row};
use crate::{Goal, Parent, PlanStep, Read, Result, Snooze};

fn select() -> SelectStatement {
    let mut q = Query::select();
    q.from(Alias::new("items"))
        .columns([
            "id", "workspace_id", "no", "title", "cas_revision", "outcome", "phase", "cycle", "revision",
            "bot_id", "project_id", "parent", "priority", "star", "archived",
            "due", "snooze", "accept_mode", "design_gate", "source", "created", "updated",
        ].map(Alias::new))
        .expr(Expr::cust("branch IS NOT NULL"))
        .expr(Expr::cust("CASE WHEN json_valid(plan) THEN json_array_length(plan) END"))
        .expr(Expr::cust("(SELECT count(*) FROM json_each(CASE WHEN json_valid(items.plan) THEN items.plan END) WHERE json_extract(value, '$.done') = 1)"))
        .expr(Expr::cust("CASE WHEN phase='closing' THEN json_extract(closing, '$.kind') END"))
        .expr(Expr::cust("(SELECT count(*) FROM item_goals WHERE item_id=items.id)"))
        .expr(Expr::cust("(SELECT json_group_array(tag_id) FROM (SELECT tag_id FROM item_tags WHERE item_id=items.id ORDER BY rowid))"))
        .expr(Expr::cust("(SELECT json_group_array(dep_id) FROM (SELECT dep_id FROM item_deps WHERE item_id=items.id ORDER BY created,dep_id))"))
        .expr(Expr::cust("(SELECT json_group_array(json_object('kind',kind,'status',status,'required',required,'revision',revision,'tag',json_extract(evidence,'$.tag'),'wait_owner',wait_owner,'wait_started_at',wait_started_at,'wait_deadline',wait_deadline,'wait_on_timeout',wait_on_timeout)) FROM (SELECT * FROM item_operations WHERE item_id=items.id AND cycle=items.cycle AND status NOT IN ('succeeded','waived') ORDER BY created,id))"))
        // The detail observer refetches when its own facts change, even if the list looks the same.
        .expr(Expr::cust("json_array(
            (SELECT max(id) FROM timeline WHERE item_id=items.id),
            (SELECT json_array(count(*), max(rowid)) FROM artifacts WHERE item_id=items.id),
            (SELECT json_array(count(*), max(updated)) FROM annotations WHERE item_id=items.id),
            (SELECT follow FROM thread_dispatch_refs WHERE target_item_id=items.id AND effect_kind='create_item' LIMIT 1),
            (SELECT json_array(count(*), max(created), json_group_array(json_array(dep_id, reason, source))) FROM (SELECT dep_id, created, reason, source FROM item_deps WHERE item_id=items.id ORDER BY dep_id)),
            (SELECT json_array(count(*), json_group_array(item_id)) FROM (SELECT item_id FROM item_deps WHERE dep_id=items.id ORDER BY item_id)),
            (SELECT json_array(count(*), max(created), json_group_array(json_array(predicate, object_id, props, source))) FROM (SELECT predicate, object_id, created, props, source FROM links WHERE workspace_id=items.workspace_id AND subject_type='item' AND subject_id=items.id AND predicate IN ('related','from') AND object_type='item' ORDER BY predicate, object_id)),
            (SELECT json_array(count(*), max(created), json_group_array(json_array(subject_id, props, source))) FROM (SELECT subject_id, created, props, source FROM links WHERE workspace_id=items.workspace_id AND object_type='item' AND object_id=items.id AND predicate='related' AND subject_type='item' ORDER BY subject_id))
        )"))
        .expr(Expr::cust("(SELECT fact FROM bot_placements WHERE item_id=items.id AND fact IS NOT NULL ORDER BY seq DESC LIMIT 1)"))
        .expr(Expr::cust("(SELECT json_group_array(json_object('repository',repository,'number',number,'target',target,'head',head,'base',base,'required',json(CASE required WHEN 1 THEN 'true' ELSE 'false' END))) FROM (SELECT repository,number,target,head,base,required FROM item_delivery_refs WHERE item_id=items.id AND cycle=items.cycle AND scope=COALESCE((SELECT MAX(version) FROM item_goals WHERE item_id=items.id),0) ORDER BY repository,number))"))
        .column(Alias::new("acceptance"))
        .expr(Expr::cust("EXISTS (SELECT 1 FROM item_dependency_waits w WHERE w.item_id=items.id AND w.cycle=items.cycle AND w.state='waiting') OR EXISTS (SELECT 1 FROM item_deps d LEFT JOIN items p ON p.id=d.dep_id WHERE d.item_id=items.id AND (p.phase IS NOT 'closed' OR p.outcome IS NOT 'completed'))"))
        .expr(Expr::cust("(SELECT json_object('wait_owner',w.wait_owner,'wait_started_at',w.wait_started_at,'wait_deadline',w.wait_deadline,'wait_on_timeout',w.wait_on_timeout) FROM item_dependency_waits w WHERE w.item_id=items.id AND w.cycle=items.cycle AND w.state='waiting' LIMIT 1)"))
        .expr(Expr::cust("EXISTS (SELECT 1 FROM item_dispatch_jobs d WHERE d.item_id=items.id)"))
        .expr(Expr::cust("EXISTS (SELECT 1 FROM wf_runs r WHERE r.parent_item_id=items.id AND r.parent_cycle=items.cycle AND r.status='running' AND r.single_session_override=0)"))
        .column(Alias::new("title_fallback"))
        .expr(Expr::cust("EXISTS (SELECT 1 FROM decisions d WHERE d.workspace_id=items.workspace_id AND d.item_id=items.id AND d.status='open')"))
        .expr(Expr::cust("EXISTS (SELECT 1 FROM queued q JOIN sessions s ON s.id=q.session_id WHERE s.workspace_id=items.workspace_id AND s.item_id=items.id AND s.status<>'ended')"))
        .expr(Expr::cust("items.cwd IS NULL AND EXISTS (SELECT 1 FROM sessions s WHERE s.workspace_id=items.workspace_id AND s.item_id=items.id AND s.status<>'ended')"))
        .expr(Expr::cust("(
            (SELECT COUNT(*) FROM item_deps d JOIN items t ON t.id=d.dep_id WHERE d.item_id=items.id AND t.workspace_id=items.workspace_id AND t.kind='task')
            + (SELECT COUNT(*) FROM (
                SELECT l.object_id AS tid FROM links l JOIN items t ON t.id=l.object_id AND t.workspace_id=l.workspace_id AND t.kind='task'
                WHERE l.workspace_id=items.workspace_id AND l.subject_type='item' AND l.subject_id=items.id AND l.predicate='related' AND l.object_type='item'
                UNION
                SELECT l.subject_id AS tid FROM links l JOIN items t ON t.id=l.subject_id AND t.workspace_id=l.workspace_id AND t.kind='task'
                WHERE l.workspace_id=items.workspace_id AND l.object_type='item' AND l.object_id=items.id AND l.predicate='related' AND l.subject_type='item'
            ))
            + (SELECT COUNT(*) FROM links l JOIN items t ON t.id=l.object_id AND t.workspace_id=l.workspace_id AND t.kind='task'
               WHERE l.workspace_id=items.workspace_id AND l.subject_type='item' AND l.subject_id=items.id AND l.predicate='from' AND l.object_type='item')
        )"))
        .and_where(Expr::col(Alias::new("kind")).eq("task"));
    q
}

#[derive(Deserialize)]
struct StoredWait {
    wait_owner: String,
    wait_started_at: i64,
    wait_deadline: i64,
    wait_on_timeout: String,
}

impl StoredWait {
    fn decode(self) -> Option<steve_types::WaitContract> {
        crate::wait_repo::decode_contract(
            self.wait_owner,
            self.wait_started_at,
            self.wait_deadline,
            self.wait_on_timeout,
        )
        .ok()
    }
}

#[derive(Deserialize)]
struct Operation {
    kind: String,
    status: String,
    required: i64,
    revision: i64,
    tag: Option<String>,
    wait_owner: String,
    wait_started_at: i64,
    wait_deadline: i64,
    wait_on_timeout: String,
}

fn apply_operations(v: &mut ItemView, revision: i64, ops: Vec<Operation>) {
    let closing = match v.state {
        ItemState::Closing { request, .. } => Some(request),
        ItemState::Closed { .. } | ItemState::Ready | ItemState::Active | ItemState::Paused => None,
    };
    let mut waits = false;
    for op in ops {
        let required = op.required != 0 && op.revision == revision;
        waits |= matches!(op.status.as_str(), "running" | "unknown")
            || (required && closing == Some(CloseKind::Complete));
        if op.status == "running" {
            v.active_operations += 1;
        }
        let kind = match op.status.as_str() {
            "unknown" => "unknown_effect",
            "failed" if required && closing.is_some() => "failure",
            "pending" | "running" if required && closing.is_some() => "operation",
            _ => continue,
        };
        let wait = crate::wait_repo::decode_contract(
            op.wait_owner,
            op.wait_started_at,
            op.wait_deadline,
            op.wait_on_timeout,
        )
        .ok();
        v.op_blockers.push(OperationBlocker {
            kind: kind.into(),
            op_kind: op.kind,
            tag: op.tag,
            wait,
        });
    }
    if let ItemState::Closing { waits: reasons, .. } = &mut v.state
        && waits
    {
        reasons.push(ItemWait::Operation);
    }
}

fn row(r: &Row<'_>) -> Result<ItemView> {
    let phase: ItemPhase = r
        .get::<String>(6)?
        .parse::<ItemPhase>()
        .map_err(|error| crate::StoreError::Rejected(error.to_string()))?;
    let parent = r
        .get::<Option<Json<Parent>>>(11)
        .ok()
        .flatten()
        .map(|Json(p)| ItemParent {
            item: p.item.flatten().map(Into::into),
            session: p.session.flatten().map(Into::into),
            at: p.at.flatten().map(Millis),
        });
    let snooze = r
        .get::<Option<Json<Snooze>>>(16)
        .ok()
        .flatten()
        .map(|Json(s)| ItemSnooze {
            label: s.label,
            until: Millis(s.until),
        });
    let revision: i64 = r.get(4)?;
    let delivery_revision: i64 = r.get(8)?;
    let mut stamp = DefaultHasher::new();
    revision.hash(&mut stamp);
    r.get::<String>(30)?.hash(&mut stamp);
    let delivery: Vec<steve_types::DeliveryRef> = r.get::<Json<Vec<_>>>(32)?.0;
    let outcome: Option<String> = r.get(5)?;
    let acceptance: Option<String> = r.get(33)?;
    let state = match phase {
        ItemPhase::Closed => ItemState::Closed {
            outcome: match outcome.as_deref() {
                Some("completed") => ItemOutcome::Finished,
                Some("failed") => ItemOutcome::Failed,
                _ => ItemOutcome::Cancelled,
            },
            by: match acceptance.as_deref() {
                Some("owner") => ClosedBy::Owner,
                Some("human" | "waived") => ClosedBy::Acceptance,
                Some("automatic" | "delegated") => ClosedBy::Rule,
                _ => ClosedBy::Unknown,
            },
        },
        ItemPhase::Paused => ItemState::Paused,
        ItemPhase::Closing => ItemState::Closing {
            request: match r.get::<Option<String>>(25)?.as_deref() {
                Some("cancel") => CloseKind::Cancel,
                Some("fail") => CloseKind::Fail,
                _ => CloseKind::Complete,
            },
            waits: delivery
                .iter()
                .any(|reference| reference.required)
                .then_some(ItemWait::Delivery)
                .into_iter()
                .collect(),
        },
        ItemPhase::Ready => ItemState::Ready,
        ItemPhase::Active => ItemState::Active,
    };
    let bot_id: Option<steve_types::BotId> = r.get::<Option<String>>(9)?.map(Into::into);
    let mut waits = Vec::new();
    if !matches!(state, ItemState::Closed { .. }) {
        if r.get::<bool>(34)? {
            waits.push(ItemWait::Prerequisite);
        }
        if bot_id.is_none() && r.get::<bool>(36)? {
            waits.push(ItemWait::Dispatching);
        }
        if r.get::<bool>(37)? {
            waits.push(ItemWait::Workflow);
        }
        if r.get::<bool>(39)? {
            waits.push(ItemWait::Decision);
        }
        if r.get::<bool>(40)? {
            waits.push(ItemWait::Queued);
        }
    }
    let project_pending_next_session =
        !matches!(state, ItemState::Closed { .. }) && r.get::<bool>(41)?;
    let prerequisite_wait = if !matches!(state, ItemState::Closed { .. }) {
        r.get::<Option<Json<StoredWait>>>(35)
            .ok()
            .flatten()
            .and_then(|Json(w)| w.decode())
    } else {
        None
    };
    let raw_source: String = r.get(19)?;
    let (_source_label, source) = crate::types::parse_item_source_json(&raw_source)?;
    let mut v = ItemView {
        placement: r
            .get::<Option<Json<BotPlacement>>>(31)?
            .map(|Json(f)| f.explanation),
        id: r.get::<String>(0)?.into(),
        ws: r.get::<String>(1)?.into(),
        no: r.get(2)?,
        title: r.get(3)?,
        state,
        cycle: r.get(7)?,
        revision,
        delivery_revision,
        delivery,
        bot_id,
        project_id: r.get::<Option<String>>(10)?.map(Into::into),
        parent,
        priority: r.get(12)?,
        star: r.get(13)?,
        archived: r.get(14)?,
        due: r.get(15)?,
        snooze,
        accept_mode: r.get(17)?,
        design_gate: r.get(18)?,
        source,
        created: Millis(r.get(20)?),
        updated: Millis(r.get(21)?),
        plan_done: r.get::<i64>(24)? as u32,
        plan_total: r.get::<Option<i64>>(23)?.unwrap_or_default() as u32,
        goals: r.get::<i64>(26)? as u32,
        tags: r.get::<Json<Vec<_>>>(27)?.0,
        deps: r.get::<Json<Vec<_>>>(28)?.0,
        relations_count: r.get::<i64>(42)? as u32,
        waits,
        prerequisite_wait,
        op_blockers: Vec::new(),
        active_operations: 0,
        detail_stamp: stamp.finish() & ((1 << 53) - 1),
        has_branch: r.get(22)?,
        title_fallback: r.get(38)?,
        project_pending_next_session,
        release_status: None,
    };
    apply_operations(&mut v, delivery_revision, r.get::<Json<Vec<_>>>(29)?.0);
    Ok(v)
}

fn json_truthy(v: Option<&serde_json::Value>) -> bool {
    match v {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::Number(n)) => n.as_i64() == Some(1),
        _ => false,
    }
}

/// Decodes a settled `approve` / `release` decision result into [`ItemReleaseStatus`].
/// Abandoned releases (`outcome = "unknown"`) open their own `release` fail card instead of
/// showing an item release badge, so they return `None` here (matching `marks::release_value`).
pub fn decode_release_status(
    decision_id: &str,
    status: &str,
    result: Option<&serde_json::Value>,
) -> Option<ItemReleaseStatus> {
    if status != "resolved" {
        return None;
    }
    let obj = result?.as_object()?;
    if !json_truthy(obj.get("approved")) {
        return None;
    }
    let outcome = obj
        .get("outcome")
        .and_then(serde_json::Value::as_str)?
        .parse::<ReleaseOutcome>()
        .ok()?;
    let target_kind = match obj.get("kind").and_then(serde_json::Value::as_str) {
        Some("hub") => Some(ReleaseTargetKind::Hub),
        Some("web") => Some(ReleaseTargetKind::Web),
        Some("hub+web") => Some(ReleaseTargetKind::HubAndWeb),
        _ => None,
    };
    let opt_str = |key: &str| {
        obj.get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let hub_only = outcome == ReleaseOutcome::Failed
        && json_truthy(obj.get("hub_ok"))
        && !json_truthy(obj.get("web_ok"));
    Some(ItemReleaseStatus {
        decision_id: decision_id.to_owned().into(),
        outcome,
        target_kind,
        version: opt_str("version"),
        reason: opt_str("reason"),
        note: opt_str("note"),
        hub_only,
    })
}

fn hydrate_release_statuses(c: &mut impl Read, mut rows: Vec<ItemView>) -> Result<Vec<ItemView>> {
    if rows.is_empty() {
        return Ok(rows);
    }
    let mut by_ws: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, row) in rows.iter().enumerate() {
        by_ws.entry(row.ws.to_string()).or_default().push(idx);
    }
    for (ws, indices) in by_ws {
        let mut item_ids: Vec<String> = indices.iter().map(|&i| rows[i].id.to_string()).collect();
        item_ids.sort_unstable();
        item_ids.dedup();
        let mut decoded_by_item: HashMap<String, ItemReleaseStatus> = HashMap::new();
        for chunk in item_ids.chunks(CHUNK) {
            let open_release_items: HashSet<String> = c
                .all(
                    Query::select()
                        .distinct()
                        .column(Alias::new("item_id"))
                        .from(Alias::new("decisions"))
                        .and_where(Expr::col(Alias::new("workspace_id")).eq(ws.as_str()))
                        .and_where(
                            Expr::col(Alias::new("item_id"))
                                .is_in(chunk.iter().map(String::as_str)),
                        )
                        .and_where(Expr::col(Alias::new("subject_type")).eq("release"))
                        .and_where(Expr::col(Alias::new("status")).eq("open")),
                    |r| r.get(0),
                )?
                .into_iter()
                .collect();
            let candidate_ids: Vec<&str> = chunk
                .iter()
                .map(String::as_str)
                .filter(|id| !open_release_items.contains(*id))
                .collect();
            if candidate_ids.is_empty() {
                continue;
            }
            // Match historical `itemRel` semantics: pick the newest release decision first, then
            // decode its outcome (so a later non-approved/expired release does not fall back to an
            // older released card).
            let settled_rows: Vec<(String, String, String, Option<String>)> = c.all(
                Query::select()
                    .columns(["id", "item_id", "status", "result"].map(Alias::new))
                    .from(Alias::new("decisions"))
                    .and_where(Expr::col(Alias::new("workspace_id")).eq(ws.as_str()))
                    .and_where(Expr::col(Alias::new("item_id")).is_in(candidate_ids))
                    .and_where(Expr::col(Alias::new("kind")).eq("approve"))
                    .and_where(Expr::col(Alias::new("subject_type")).eq("release"))
                    .and_where(Expr::col(Alias::new("status")).ne("open"))
                    .order_by(Alias::new("created"), Order::Desc)
                    .order_by(Alias::new("id"), Order::Desc),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            let mut seen_items: HashSet<String> = HashSet::new();
            for (dec_id, item_id, status, result_raw) in settled_rows {
                if !seen_items.insert(item_id.clone()) {
                    continue;
                }
                let result_val = result_raw
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
                if let Some(rel) = decode_release_status(&dec_id, &status, result_val.as_ref()) {
                    decoded_by_item.insert(item_id, rel);
                }
            }
        }
        if decoded_by_item.is_empty() {
            continue;
        }
        // Check failure suppression against thread_notices for open items with Failed / NotReleased.
        let mut fail_item_ids: Vec<String> = Vec::new();
        let mut fail_dec_ids: Vec<String> = Vec::new();
        for &idx in &indices {
            let row = &rows[idx];
            if matches!(row.state, ItemState::Closed { .. }) {
                continue;
            }
            if let Some(rel) = decoded_by_item.get(row.id.as_str())
                && matches!(
                    rel.outcome,
                    ReleaseOutcome::Failed | ReleaseOutcome::NotReleased
                )
            {
                fail_item_ids.push(row.id.to_string());
                fail_dec_ids.push(rel.decision_id.to_string());
            }
        }
        let mut dismissed_dec_ids: HashSet<String> = HashSet::new();
        for chunk in fail_dec_ids.chunks(CHUNK) {
            let dismissed: Vec<(String, Option<String>, String)> =
                c.all(
                    Query::select()
                        .columns(["id", "causal_key", "kind"].map(Alias::new))
                        .from(Alias::new("thread_notices"))
                        .and_where(Expr::col(Alias::new("workspace_id")).eq(ws.as_str()))
                        .and_where(Expr::col(Alias::new("closed_at")).is_not_null())
                        .and_where(
                            Expr::col(Alias::new("causal_key"))
                                .is_in(chunk.iter().map(String::as_str))
                                .or(Expr::col(Alias::new("id"))
                                    .is_in(chunk.iter().map(String::as_str))),
                        ),
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?;
            for (id, causal_key, kind) in dismissed {
                let key = if kind == "alert" {
                    causal_key.unwrap_or(id)
                } else {
                    id
                };
                dismissed_dec_ids.insert(key);
            }
        }
        let mut closed_fail_notice_items: HashSet<String> = HashSet::new();
        for chunk in fail_item_ids.chunks(CHUNK) {
            let order = c.db().dialect().insertion_order(None);
            let notice_rows: Vec<(String, String, Option<i64>)> = c.all(
                Query::select()
                    .columns(["item_id", "level", "closed_at"].map(Alias::new))
                    .from(Alias::new("thread_notices"))
                    .and_where(Expr::col(Alias::new("workspace_id")).eq(ws.as_str()))
                    .and_where(
                        Expr::col(Alias::new("item_id")).is_in(chunk.iter().map(String::as_str)),
                    )
                    .and_where(Expr::col(Alias::new("kind")).eq("release"))
                    .order_by(Alias::new("created"), Order::Desc)
                    .order_by_expr(order, Order::Desc),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let mut newest_seen: HashSet<String> = HashSet::new();
            for (item_id, level, closed_at) in notice_rows {
                if !newest_seen.insert(item_id.clone()) {
                    continue;
                }
                if level == "fail" && closed_at.is_some() {
                    closed_fail_notice_items.insert(item_id);
                }
            }
        }
        for &idx in &indices {
            let row = &mut rows[idx];
            let Some(rel) = decoded_by_item.get(row.id.as_str()) else {
                continue;
            };
            if matches!(
                rel.outcome,
                ReleaseOutcome::Failed | ReleaseOutcome::NotReleased
            ) && (matches!(row.state, ItemState::Closed { .. })
                || dismissed_dec_ids.contains(rel.decision_id.as_str())
                || closed_fail_notice_items.contains(row.id.as_str()))
            {
                continue;
            }
            row.release_status = Some(rel.clone());
        }
    }
    Ok(rows)
}

fn hydrate(c: &mut impl Read, rows: Vec<ItemView>) -> Result<Vec<ItemView>> {
    hydrate_release_statuses(c, rows)
}

/// Full text read only when opening an item's detail.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemText {
    pub plan: Vec<PlanStep>,
    pub goals_list: Vec<Goal>,
}

/// One corrupt item row skipped during isolated projection loading/flushing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedItemRow {
    pub ws: String,
    pub id: String,
    pub error: crate::ItemSourceError,
}

/// Result of an isolated [`ItemViews`] batch read: valid hydrated views plus skipped corrupt rows.
#[derive(Debug, Clone)]
pub struct ItemViewBatch {
    pub views: Vec<ItemView>,
    pub skipped: Vec<SkippedItemRow>,
}

fn row_isolated(r: &Row<'_>) -> Result<std::result::Result<ItemView, SkippedItemRow>> {
    match row(r) {
        Ok(view) => Ok(Ok(view)),
        Err(crate::StoreError::InvalidItemSource(error)) => Ok(Err(SkippedItemRow {
            ws: r.get(1)?,
            id: r.get(0)?,
            error,
        })),
        Err(other) => Err(other),
    }
}

fn split_and_hydrate(
    c: &mut impl Read,
    rows: Vec<std::result::Result<ItemView, SkippedItemRow>>,
) -> Result<ItemViewBatch> {
    let mut valid = Vec::with_capacity(rows.len());
    let mut skipped = Vec::new();
    for entry in rows {
        match entry {
            Ok(view) => valid.push(view),
            Err(skip) => skipped.push(skip),
        }
    }
    let views = hydrate(c, valid)?;
    Ok(ItemViewBatch { views, skipped })
}

pub struct ItemViews<'a, C>(pub(super) &'a mut C);

impl<C: Read> ItemViews<'_, C> {
    pub fn text(&mut self, ws: &str, id: &str) -> Result<Option<ItemText>> {
        let Some(plan) = self.0.one(
            Query::select()
                .column(Alias::new("plan"))
                .from(Alias::new("items"))
                .and_where(super::column("workspace_id").eq(ws))
                .and_where(super::column("id").eq(id)),
            |r| {
                Ok(r.get::<Json<Vec<PlanStep>>>(0)
                    .map(|p| p.0)
                    .unwrap_or_default())
            },
        )?
        else {
            return Ok(None);
        };
        let goals_list = self.0.all(
            Query::select()
                .columns(["version", "text", "created"].map(Alias::new))
                .from(Alias::new("item_goals"))
                .and_where(super::column("item_id").eq(id))
                .order_by(Alias::new("version"), sea_query::Order::Asc),
            |r| {
                Ok(Goal {
                    version: r.get(0)?,
                    text: r.get(1)?,
                    created: r.get(2)?,
                })
            },
        )?;
        Ok(Some(ItemText { plan, goals_list }))
    }

    /// Reads hot items while isolating corrupt `items.source` rows into [`ItemViewBatch::skipped`]
    /// so one bad row never blocks startup snapshot loading.
    pub fn hot_isolated(&mut self) -> Result<ItemViewBatch> {
        let rows = self.0.all(
            select().and_where(Expr::col(Alias::new("archived")).eq(false)),
            row_isolated,
        )?;
        split_and_hydrate(self.0, rows)
    }

    pub fn of(&mut self, ws: &str, ids: &[String]) -> Result<Vec<ItemView>> {
        let rows = read_ids(self.0, select(), ws, ids, row)?;
        hydrate(self.0, rows)
    }

    /// Reads requested items while isolating corrupt `items.source` rows into
    /// [`ItemViewBatch::skipped`] so one bad row never stalls workspace view flushes.
    pub fn of_isolated(&mut self, ws: &str, ids: &[String]) -> Result<ItemViewBatch> {
        let rows = read_ids(self.0, select(), ws, ids, row_isolated)?;
        split_and_hydrate(self.0, rows)
    }

    pub fn archived(
        &mut self,
        ws: &str,
        options: &Page,
    ) -> Result<(Vec<ItemView>, Option<String>)> {
        let (rows, next) = page(
            self.0,
            select().and_where(Expr::col(Alias::new("archived")).eq(true)),
            ws,
            options,
            "updated",
            row,
            |v| (v.updated.0, v.id.as_str()),
        )?;
        let views = hydrate(self.0, rows)?;
        Ok((views, next))
    }
}
