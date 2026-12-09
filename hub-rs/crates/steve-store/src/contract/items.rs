use crate::contract::{Json, Q};
use crate::{Read, Result, W};
use sea_query::{Expr, ExprTrait, Func, Order, Query};
use std::collections::{HashMap, HashSet};
use steve_types::{ItemWorkflowChildSession, SessionSubtaskSummary, SessionSubtaskUsage};

/// `(title, phase)` of an item in a workspace.
pub fn item_brief(c: &mut impl Read, ws: &str, id: &str) -> Result<Option<(String, String)>> {
    c.one(
        Query::select()
            .columns(["title", "phase"])
            .from("items")
            .and_where(Expr::col("id").eq(id))
            .and_where(Expr::col("workspace_id").eq(ws)),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

fn append_goal_version_in(tx: &mut W<'_>, id: &str, goal: &str, now: i64) -> Result<()> {
    let last: Option<i64> = tx
        .one(
            Query::select()
                .expr(Func::max(Expr::col("version")))
                .from("item_goals")
                .and_where(Expr::col("item_id").eq(id)),
            |r| r.get::<Option<i64>>(0),
        )?
        .flatten();
    let next_version = last.unwrap_or(0) + 1;
    tx.exec(
        Query::insert()
            .into_table("item_goals")
            .columns(["item_id", "version", "text", "created"])
            .values_panic([id.into(), next_version.into(), goal.into(), now.into()]),
    )?;
    Ok(())
}

/// Appends a new goal version to an existing item without changing its title inside `tx`.
/// Returns `false` if the item no longer exists in `ws`.
pub fn append_goal_in(tx: &mut W<'_>, ws: &str, id: &str, goal: &str, now: i64) -> Result<bool> {
    if item_brief(tx, ws, id)?.is_none() {
        return Ok(false);
    }
    tx.exec(
        Query::update()
            .table("items")
            .value("updated", now)
            .and_where(Expr::col("id").eq(id))
            .and_where(Expr::col("workspace_id").eq(ws)),
    )?;
    append_goal_version_in(tx, id, goal, now)?;
    tx.emit(steve_types::DomainEvent::from(
        steve_types::WorkEvent::Item {
            ws: ws.to_string().into(),
            id: id.to_string().into(),
        },
    ));
    Ok(true)
}

/// The item whose branch is `branch` in `project` (newest first).
pub fn item_for_branch(
    c: &mut impl Read,
    ws: &str,
    branch: &str,
    project: &str,
) -> Result<Option<String>> {
    c.one(
        Query::select()
            .columns(["id"])
            .from("items")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("branch").eq(branch))
            .and_where(Expr::col("project_id").eq(project))
            .order_by("created", Order::Desc)
            .limit(1),
        |r| r.get(0),
    )
}

pub fn open_cycle(c: &mut impl Read, ws: &str, item: &str) -> Result<Option<i64>> {
    c.one(
        Query::select()
            .column("cycle")
            .from("items")
            .and_where(Expr::col("id").eq(item))
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("phase").ne("closed")),
        |row| row.get(0),
    )
}

/// A timeline line `steve sys <text>` (what the TS Hub writes for system notes).
pub fn add_timeline(c: &mut W<'_>, item: &str, text: &str, now: i64) -> Result<()> {
    store_timeline(c, item, "steve", "sys", text, None, None, now)
}

/// A coded system timeline line (`steve sys`) that emits `WorkEvent::Item` and renders through
/// Hub i18n in the viewer's language.
#[allow(clippy::too_many_arguments)]
pub fn add_sys_timeline_coded(
    w: &mut W<'_>,
    ws: &str,
    item: &str,
    session: Option<&str>,
    code: &str,
    params: &serde_json::Value,
    fallback: &str,
    now: i64,
) -> Result<()> {
    let params_str = serde_json::to_string(params)?;
    store_timeline_coded(
        w,
        item,
        "steve",
        "sys",
        fallback,
        session,
        None,
        Some(code),
        Some(&params_str),
        now,
    )?;
    w.emit(steve_types::DomainEvent::from(
        steve_types::WorkEvent::Item {
            ws: ws.into(),
            id: steve_types::ItemId::from(item.to_owned()),
        },
    ));
    Ok(())
}

/// A progress report supplied by the item executor.
pub fn add_progress(w: &mut W<'_>, item: &str, actor: &str, text: &str, at: i64) -> Result<()> {
    store_timeline(w, item, actor, "progress", text, None, None, at)
}

/// Records a visible, non-folded pre-authorized action trace on an item's timeline, emits
/// `WorkEvent::Item`, and writes an audit record so nothing executed under pre-authorization is
/// ever invisible.
#[allow(clippy::too_many_arguments)]
pub fn add_preauthorized_trace(
    w: &mut W<'_>,
    ws: &str,
    item: &str,
    session: Option<&str>,
    class: steve_types::PreauthorizedActionClass,
    summary: &str,
    params: &serde_json::Value,
    at: i64,
) -> Result<()> {
    let code = class.trace_code();
    let params_str = serde_json::to_string(params)?;
    store_timeline_coded(
        w,
        item,
        steve_types::PREAUTHORIZED_APPROVAL_ACTOR,
        steve_types::PREAUTHORIZED_TIMELINE_KIND,
        summary,
        session,
        None,
        Some(code),
        Some(&params_str),
        at,
    )?;
    w.emit(steve_types::DomainEvent::from(
        steve_types::WorkEvent::Item {
            ws: ws.into(),
            id: steve_types::ItemId::from(item.to_owned()),
        },
    ));
    w.audit(
        ws,
        steve_types::PREAUTHORIZED_APPROVAL_ACTOR,
        code,
        item,
        params,
    )?;
    Ok(())
}

/// Latest `kind='progress'` line on `item`, if any.
pub fn latest_progress(r: &mut impl Read, item: &str) -> Result<Option<String>> {
    r.one(
        Query::select()
            .column("text")
            .from("timeline")
            .and_where(Expr::col("item_id").eq(item))
            .and_where(Expr::col("kind").eq("progress"))
            .order_by("id", sea_query::Order::Desc)
            .limit(1),
        |row| row.get(0),
    )
}

pub(crate) fn store_timeline_coded(
    w: &mut W<'_>,
    item: &str,
    actor: &str,
    kind: &str,
    text: &str,
    session: Option<&str>,
    files: Option<&str>,
    code: Option<&str>,
    params: Option<&str>,
    now: i64,
) -> Result<()> {
    w.exec(
        Query::insert()
            .into_table("timeline")
            .columns([
                "item_id",
                "ts",
                "actor",
                "kind",
                "text",
                "session_id",
                "files",
                "code",
                "params",
            ])
            .values_panic([
                item.into(),
                now.into(),
                actor.into(),
                kind.into(),
                text.into(),
                session.into(),
                files.into(),
                code.into(),
                params.into(),
            ]),
    )?;
    Ok(())
}

pub(crate) fn store_timeline(
    w: &mut W<'_>,
    item: &str,
    actor: &str,
    kind: &str,
    text: &str,
    session: Option<&str>,
    files: Option<&str>,
    now: i64,
) -> Result<()> {
    store_timeline_coded(w, item, actor, kind, text, session, files, None, None, now)
}

/// An artifact, unless the item already has one of that kind at that location. `true` if added.
pub fn add_artifact_once(
    c: &mut W<'_>,
    item: &str,
    kind: &str,
    title: &str,
    location: &str,
    now: i64,
) -> Result<bool> {
    let has: bool = c
        .one(
            Query::select()
                .expr(Expr::cust("1"))
                .from("artifacts")
                .and_where(Expr::col("item_id").eq(item))
                .and_where(Expr::col("kind").eq(kind))
                .and_where(Expr::col("location").eq(location))
                .limit(1),
            |_| Ok(()),
        )
        .map(|row| row.is_some())?;
    if has {
        return Ok(false);
    }
    c.exec(
        Query::insert()
            .into_table("artifacts")
            .columns(["id", "item_id", "kind", "title", "location", "created"])
            .values_panic([
                Expr::val(crate::uid("art")),
                Expr::val(item),
                Expr::val(kind),
                Expr::val(title),
                Expr::val(location),
                Expr::val(now),
            ]),
    )?;
    Ok(true)
}

pub fn item_workspace(c: &mut impl Read, id: &str) -> Result<Option<String>> {
    c.one(
        Query::select()
            .columns(["workspace_id"])
            .from("items")
            .and_where(Expr::col("id").eq(id)),
        |r| r.get(0),
    )
}

pub fn requested_by(r: &mut impl Read, item: &str) -> Result<Option<String>> {
    Ok(r.one(
        Query::select()
            .column("requested_by")
            .from("items")
            .and_where(Expr::col("id").eq(item)),
        |row| row.get::<Option<String>>(0),
    )?
    .flatten())
}

pub fn running_tasks(c: &mut impl Read, ws: &str) -> Result<Vec<String>> {
    c.all(
        Query::select()
            .column("id")
            .from("items")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("kind").eq("task"))
            .and_where(Expr::col("archived").eq(0_i64))
            .and_where(Expr::col("phase").eq("active"))
            .order_by("updated", Order::Desc),
        |row| row.get(0),
    )
}

pub fn unarchive(w: &mut W<'_>, id: &str) -> Result<()> {
    w.exec(
        Query::update()
            .table("items")
            .value("archived", 0_i64)
            .and_where(Expr::col("id").eq(id)),
    )?;
    Ok(())
}

pub fn existing_ids(
    read: &mut impl Read,
    ws: &str,
    ids: &[&str],
) -> Result<std::collections::HashSet<String>> {
    let ids = read.db().dialect().text_array(ids)?;
    Ok(read
        .all(
            Query::select()
                .column("id")
                .from("items")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("id").in_subquery(ids)),
            |r| r.get(0),
        )?
        .into_iter()
        .collect())
}

#[derive(Clone)]
pub struct LinkedItem {
    pub id: String,
    pub title: String,
    pub phase: String,
    pub archived: bool,
}

impl LinkedItem {
    pub fn is_open(&self) -> bool {
        !self.archived && self.phase != "closed"
    }
}

pub fn linked_items(c: &mut impl Read, ws: &str, ids: &[String]) -> Result<Vec<LinkedItem>> {
    let selected = c.db().dialect().text_array(ids)?;
    let rows = c.all(
        Query::select()
            .columns(["id", "title", "phase", "archived"])
            .from("items")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").in_subquery(selected)),
        |r| {
            Ok(LinkedItem {
                id: r.get(0)?,
                title: r.get(1)?,
                phase: r.get(2)?,
                archived: r.get::<i64>(3)? != 0,
            })
        },
    )?;
    let mut by_id = rows
        .into_iter()
        .map(|row| (row.id.clone(), row))
        .collect::<std::collections::HashMap<_, _>>();
    Ok(ids.iter().filter_map(|id| by_id.remove(id)).collect())
}

pub fn open_items(c: &mut impl Read, ids: &[String]) -> Result<Vec<(String, String, String)>> {
    let selected = c.db().dialect().text_array(ids)?;
    let rows = c.all(
        Query::select()
            .columns(["id", "title", "phase"])
            .from("items")
            .and_where(Expr::col("id").in_subquery(selected))
            .and_where(Expr::col("archived").eq(0_i64))
            .and_where(Expr::col("phase").ne("closed")),
        |r| {
            Ok((
                r.get::<String>(0)?,
                r.get::<String>(1)?,
                r.get::<String>(2)?,
            ))
        },
    )?;
    let by_id: std::collections::HashMap<_, _> =
        rows.iter().map(|row| (row.0.as_str(), row)).collect();
    Ok(ids
        .iter()
        .filter_map(|id| by_id.get(id.as_str()).map(|r| (*r).clone()))
        .collect())
}

pub fn has_recent_user_note(c: &mut impl Read, item: &str, since: i64) -> Result<bool> {
    c.one(
        Query::select()
            .column("item_id")
            .from("timeline")
            .and_where(Expr::col("item_id").eq(item))
            .and_where(Expr::col("kind").eq("me"))
            .and_where(Expr::col("ts").gte(since))
            .limit(1),
        |_| Ok(()),
    )
    .map(|row| row.is_some())
}

/// Append a system note and publish the item change with the rest of the write.
pub fn append_system_note(w: &mut W<'_>, item: &str, text: &str) -> Result<()> {
    add_timeline(w, item, text, crate::now())?;
    if let Some(workspace) = item_workspace(w, item)? {
        w.emit(steve_types::DomainEvent::from(
            steve_types::WorkEvent::Item {
                ws: workspace.into(),
                id: item.into(),
            },
        ));
    }
    Ok(())
}

/// Record the final plan with a completed item.
pub fn set_closed_plan(w: &mut W<'_>, item: &str, plan: Vec<crate::PlanStep>) -> Result<()> {
    w.exec(
        Query::update()
            .table("items")
            .value("plan", crate::repo::to_json(&plan)?)
            .value("updated", crate::now())
            .and_where(Expr::col("id").eq(item)),
    )?;
    if let Some(ws) = item_workspace(w, item)? {
        w.emit(steve_types::WorkEvent::Item {
            ws: ws.into(),
            id: item.into(),
        });
    }
    Ok(())
}

pub struct RaisedItem {
    pub id: String,
    pub title: String,
    pub phase: String,
    pub current: String,
}

pub fn raised_open(
    r: &mut impl Read,
    ws: &str,
    party: &str,
    limit: u64,
) -> Result<Vec<RaisedItem>> {
    r.all(
        Query::select()
            .columns([("i", "id"), ("i", "title"), ("i", "phase")])
            .from_as("items", "i")
            .expr(Expr::cust("(SELECT text FROM timeline WHERE item_id=i.id AND kind='progress' ORDER BY id DESC LIMIT 1)"))
            .join_as(
                sea_query::JoinType::InnerJoin,
                "links",
                "l",
                Expr::col(("l", "subject_id"))
                    .equals(("i", "id"))
                    .and(Expr::col(("l", "workspace_id")).equals(("i", "workspace_id"))),
            )
            .and_where(Expr::col(("i", "workspace_id")).eq(ws))
            .and_where(Expr::col(("l", "subject_type")).eq("item"))
            .and_where(Expr::col(("l", "predicate")).eq("raised_by"))
            .and_where(Expr::col(("l", "object_type")).eq("party"))
            .and_where(Expr::col(("l", "object_id")).eq(party))
            .and_where(Expr::col(("i", "phase")).ne("closed"))
            .and_where(Expr::col(("i", "archived")).eq(0_i64))
            .order_by(("i", "updated"), sea_query::Order::Desc)
            .limit(limit),
        |row| {
            Ok(RaisedItem {
                id: row.get(0)?,
                title: row.get(1)?,
                phase: row.get(2)?,
                current: row.get::<Option<String>>(3)?.unwrap_or_default(),
            })
        },
    )
}

/// Item references associated with a message's conversation.
pub fn in_conversation(
    c: &mut impl crate::Read,
    ws: &str,
    space: &str,
) -> crate::Result<Vec<String>> {
    use sea_query::{Expr, ExprTrait, JoinType, Query};
    c.all(
        Query::select()
            .column(("ti", "target_item_id"))
            .from_as("thread_dispatch_refs", "ti")
            .join_as(
                JoinType::InnerJoin,
                "messages",
                "m",
                Expr::col(("m", "id")).eq(Expr::col(("ti", "origin_message_id"))),
            )
            .and_where(Expr::col(("m", "space")).eq(space))
            .and_where(Expr::col(("m", "workspace_id")).eq(ws))
            .and_where(Expr::col(("ti", "workspace_id")).eq(ws))
            .and_where(Expr::col(("ti", "effect_kind")).eq("create_item"))
            .and_where(Expr::col(("ti", "target_item_id")).is_not_null()),
        |r| r.get(0),
    )
}

/// Admits dependency management for a current active item with unresolved prerequisites.
pub fn dependency_management(r: &mut impl Read, item: Option<&str>) -> Result<bool> {
    let mut allowed = false;
    r.db().query(
        "SELECT EXISTS(
                    SELECT 1 FROM items i WHERE i.id=?1 AND i.phase='active'
                    AND i.archived=0
                    AND (
                        EXISTS(SELECT 1 FROM item_dependency_waits dw
                            WHERE dw.item_id=i.id AND dw.cycle=i.cycle AND dw.state='waiting')
                        OR EXISTS(SELECT 1 FROM item_deps d LEFT JOIN items dep ON dep.id=d.dep_id
                            WHERE d.item_id=i.id AND (dep.id IS NULL OR dep.phase<>'closed' OR dep.outcome IS NOT 'completed'))
                    )
                )",
        &sea_query::Values(vec![item.into()]),
        &mut |row| {
            allowed = row.get(0)?;
            Ok(())
        },
    )?;
    Ok(allowed)
}

/// Compact read-only projection of a workflow child item for `GET /api/items/{id}/workflow`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowChildSummary {
    pub title: String,
    pub progress: Option<String>,
    pub plan_done: Option<u32>,
    pub plan_total: Option<u32>,
    pub child_sessions: Vec<ItemWorkflowChildSession>,
}

#[derive(serde::Deserialize)]
struct StoredSubtaskEvent {
    #[serde(default)]
    subtask: Option<StoredSubtask>,
}

#[derive(serde::Deserialize)]
struct StoredSubtask {
    id: String,
    origin: steve_types::SessionSubtaskOrigin,
    status: steve_types::SessionSubtaskStatus,
    title: String,
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    progress: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    can_cancel: bool,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    usage: Option<SessionSubtaskUsage>,
}

fn non_empty_usage(mut u: SessionSubtaskUsage) -> Option<SessionSubtaskUsage> {
    u.cost = u.cost.filter(|c| !c.decimal.trim().is_empty());
    let has_any = u.input.is_some()
        || u.output.is_some()
        || u.cache_read.is_some()
        || u.cache_write.is_some()
        || u.reasoning.is_some()
        || u.total_tokens.is_some()
        || u.context_used.is_some()
        || u.context_limit.is_some()
        || u.cost.is_some();
    has_any.then_some(u)
}

fn merge_subtask_usage(
    prev: Option<SessionSubtaskUsage>,
    next: Option<SessionSubtaskUsage>,
) -> Option<SessionSubtaskUsage> {
    match (
        prev.and_then(non_empty_usage),
        next.and_then(non_empty_usage),
    ) {
        (None, n) => n,
        (p, None) => p,
        (Some(p), Some(n)) => non_empty_usage(SessionSubtaskUsage {
            input: n.input.or(p.input),
            output: n.output.or(p.output),
            cache_read: n.cache_read.or(p.cache_read),
            cache_write: n.cache_write.or(p.cache_write),
            reasoning: n.reasoning.or(p.reasoning),
            total_tokens: n.total_tokens.or(p.total_tokens),
            context_used: n.context_used.or(p.context_used),
            context_limit: n.context_limit.or(p.context_limit),
            cost: n.cost.or(p.cost),
        }),
    }
}

/// Batch read-only summary of persisted session-layer subtasks per session id within `ws` (zero writes).
///
/// Reduces chronological `kind = 'subtask'` events to each subtask's latest snapshot while
/// retaining first-observed `started_at`, latest `updated_at`, and explicitly reported
/// `UsageScope::Subtask` metrics without estimating missing usage.
pub fn session_subtasks_summaries(
    r: &mut impl Read,
    ws: &str,
    session_ids: &[String],
) -> Result<HashMap<String, Vec<SessionSubtaskSummary>>> {
    let mut seen = HashSet::new();
    let mut unique_ids = Vec::with_capacity(session_ids.len());
    for id in session_ids {
        if !id.is_empty() && seen.insert(id.as_str()) {
            unique_ids.push(id.clone());
        }
    }
    if unique_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let id_array = r.db().dialect().text_array(&unique_ids)?;
    let rows: Vec<(String, i64, String)> = r.all(
        Query::select()
            .column(("events", "session_id"))
            .column(("events", "ts"))
            .column(("events", "data"))
            .from("events")
            .inner_join(
                "sessions",
                Expr::col(("sessions", "id")).equals(("events", "session_id")),
            )
            .and_where(Expr::col(("sessions", "workspace_id")).eq(ws))
            .and_where(Expr::col(("events", "kind")).eq("subtask"))
            .and_where(Expr::col(("events", "session_id")).in_subquery(id_array))
            .order_by(("events", "session_id"), Order::Asc)
            .order_by(("events", "seq"), Order::Asc),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;

    let mut out: HashMap<String, Vec<SessionSubtaskSummary>> = HashMap::new();
    let mut index: HashMap<(String, String), usize> = HashMap::new();
    for (session_id, ts, raw) in rows {
        let parsed: StoredSubtaskEvent = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(error) => {
                tracing::warn!(session_id, %error, "ignoring unreadable subtask event payload");
                continue;
            }
        };
        let Some(sub) = parsed.subtask else {
            continue;
        };
        if sub.id.is_empty() {
            continue;
        }
        let usage = sub.usage.and_then(non_empty_usage);
        let key = (session_id.clone(), sub.id.clone());
        let list = out.entry(session_id).or_default();
        if let Some(&idx) = index.get(&key) {
            let prev = &mut list[idx];
            let started_at = prev.started_at.or(Some(ts));
            let merged_usage = merge_subtask_usage(prev.usage.take(), usage);
            let title = if (sub.title.is_empty() || sub.title == "Subagent")
                && !prev.title.is_empty()
                && prev.title != "Subagent"
            {
                std::mem::take(&mut prev.title)
            } else {
                sub.title
            };
            let duration_ms = match (sub.duration_ms, prev.duration_ms) {
                (Some(0) | None, Some(prev_d)) if prev_d > 0 => Some(prev_d),
                (Some(d), _) => Some(d),
                (None, prev_d) => prev_d,
            };
            *prev = SessionSubtaskSummary {
                id: sub.id,
                origin: sub.origin,
                status: sub.status,
                title,
                actor: sub.actor.or_else(|| prev.actor.take()),
                model: sub.model.or_else(|| prev.model.take()),
                progress: sub.progress.or_else(|| prev.progress.take()),
                summary: sub.summary.or_else(|| prev.summary.take()),
                error: sub.error.or_else(|| prev.error.take()),
                can_cancel: sub.can_cancel,
                duration_ms,
                started_at,
                updated_at: Some(ts),
                usage: merged_usage,
            };
        } else {
            let idx = list.len();
            index.insert(key, idx);
            list.push(SessionSubtaskSummary {
                id: sub.id,
                origin: sub.origin,
                status: sub.status,
                title: sub.title,
                actor: sub.actor,
                model: sub.model,
                progress: sub.progress,
                summary: sub.summary,
                error: sub.error,
                can_cancel: sub.can_cancel,
                duration_ms: sub.duration_ms,
                started_at: Some(ts),
                updated_at: Some(ts),
                usage,
            });
        }
    }
    Ok(out)
}

/// Batch read-only summary of workflow child items scoped to `ws` (zero writes).
pub fn workflow_child_summaries(
    r: &mut impl Read,
    ws: &str,
    ids: &[String],
) -> Result<HashMap<String, WorkflowChildSummary>> {
    let mut seen = HashSet::new();
    let mut unique_ids = Vec::with_capacity(ids.len());
    for id in ids {
        if !id.is_empty() && seen.insert(id.as_str()) {
            unique_ids.push(id.clone());
        }
    }
    if unique_ids.is_empty() {
        return Ok(HashMap::new());
    }

    struct ItemRow {
        id: String,
        title: String,
        phase: String,
        plan: Vec<crate::PlanStep>,
        closed_reason: Option<String>,
    }

    let id_array = r.db().dialect().text_array(&unique_ids)?;
    let items: Vec<ItemRow> = r.all(
        Query::select()
            .columns(["id", "title", "phase", "plan", "closed_reason"])
            .from("items")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").in_subquery(id_array)),
        |row| {
            Ok(ItemRow {
                id: row.get(0)?,
                title: row.get(1)?,
                phase: row.get(2)?,
                plan: row
                    .get::<Json<Vec<crate::PlanStep>>>(3)
                    .map(|p| p.0)
                    .unwrap_or_default(),
                closed_reason: row.get(4)?,
            })
        },
    )?;
    if items.is_empty() {
        return Ok(HashMap::new());
    }

    let scoped_ids: Vec<String> = items.iter().map(|it| it.id.clone()).collect();
    let scoped_array = r.db().dialect().text_array(&scoped_ids)?;
    let latest_progress_ids = Query::select()
        .expr(Func::max(Expr::col("id")))
        .from("timeline")
        .and_where(Expr::col("kind").eq("progress"))
        .and_where(Expr::col("item_id").in_subquery(scoped_array))
        .and_where(Expr::cust("TRIM(text) <> ''"))
        .group_by_col("item_id")
        .to_owned();
    let progress_rows: Vec<(String, String)> = r.all(
        Query::select()
            .columns(["item_id", "text"])
            .from("timeline")
            .and_where(Expr::col("id").in_subquery(latest_progress_ids)),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let mut progress_by_item: HashMap<String, String> = HashMap::with_capacity(progress_rows.len());
    for (item_id, text) in progress_rows {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            progress_by_item.insert(item_id, trimmed.to_owned());
        }
    }

    let child_sess_array = r.db().dialect().text_array(&scoped_ids)?;
    let sess_rows: Vec<(String, String, String)> = r.all(
        Query::select()
            .columns(["id", "item_id", "status"])
            .from("sessions")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("item_id").in_subquery(child_sess_array))
            .order_by("no", Order::Asc)
            .order_by("created", Order::Asc),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let sess_ids: Vec<String> = sess_rows.iter().map(|(sid, _, _)| sid.clone()).collect();
    let mut subtasks_by_sess = session_subtasks_summaries(r, ws, &sess_ids)?;
    let mut sessions_by_item: HashMap<String, Vec<ItemWorkflowChildSession>> = HashMap::new();
    for (session_id, item_id, status) in sess_rows {
        if let Some(subtasks) = subtasks_by_sess.remove(&session_id)
            && !subtasks.is_empty()
        {
            sessions_by_item
                .entry(item_id)
                .or_default()
                .push(ItemWorkflowChildSession {
                    session_id,
                    status,
                    subtasks,
                });
        }
    }

    let mut out = HashMap::with_capacity(items.len());
    for item in items {
        let (plan_done, plan_total) = if item.plan.is_empty() {
            (None, None)
        } else {
            let done = item.plan.iter().filter(|p| p.done).count() as u32;
            let total = item.plan.len() as u32;
            (Some(done), Some(total))
        };
        let latest_progress = progress_by_item.remove(&item.id);
        let progress = if item.phase == "closed" {
            latest_progress.or_else(|| {
                item.closed_reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
        } else {
            latest_progress
        };
        let child_sessions = sessions_by_item.remove(&item.id).unwrap_or_default();
        out.insert(
            item.id,
            WorkflowChildSummary {
                title: item.title,
                progress,
                plan_done,
                plan_total,
                child_sessions,
            },
        );
    }
    Ok(out)
}

/// `true` when `item` already has an active session or any session created since the prior cycle
/// closed (conservative `>=` tie-break so same-ms reopen/session creation counts as started).
pub fn has_current_cycle_session(r: &mut impl Read, item: &str, cycle: i64) -> Result<bool> {
    let prev_closed: Option<i64> = r
        .one(
            Query::select()
                .expr(Func::max(Expr::col("closed")))
                .from("item_cycles")
                .and_where(Expr::col("item_id").eq(item))
                .and_where(Expr::col("cycle").lt(cycle)),
            |row| row.get::<Option<i64>>(0),
        )?
        .flatten();
    let mut q = Query::select();
    q.column("id")
        .from("sessions")
        .and_where(Expr::col("item_id").eq(item))
        .limit(1);
    if let Some(closed_at) = prev_closed {
        q.and_where(
            Expr::col("status")
                .ne("ended")
                .or(Expr::col("created").gte(closed_at)),
        );
    }
    r.one(&q, |_| Ok(())).map(|row| row.is_some())
}
