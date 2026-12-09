use sea_query::{
    Expr, ExprTrait, Func, OnConflict, Order, Query, SelectStatement, UpdateStatement, Value,
};
use serde::{Deserialize, Serialize};

use crate::contract::Row;
use crate::{Read, Result, W};

pub struct Todos<'a, C>(pub &'a mut C);

#[derive(Serialize)]
pub struct MatterTodo {
    pub id: String,
    pub text: String,
    pub status: String,
}

impl<C: Read> Todos<'_, C> {
    pub fn for_matter(&mut self, ws: &str, matter: &str, owner: &str) -> Result<Vec<MatterTodo>> {
        self.0.all(
            Query::select()
                .columns(["id", "text", "state"])
                .from("todos")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("matter_id").eq(matter))
                .and_where(Expr::col("owner").eq(owner))
                .order_by("created", Order::Desc)
                .limit(20),
            |r| {
                Ok(MatterTodo {
                    id: r.get(0)?,
                    text: r.get(1)?,
                    status: r.get(2)?,
                })
            },
        )
    }
}

impl Todos<'_, W<'_>> {
    pub fn move_matter(&mut self, ws: &str, from: &str, into: &str) -> Result<()> {
        self.0.exec(
            Query::update()
                .table("todos")
                .value("matter_id", into)
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("matter_id").eq(from)),
        )?;
        Ok(())
    }
}
fn default_assignee() -> String {
    "owner".to_string()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TodoFields {
    pub text: String,
    pub kind: String,
    #[serde(default = "default_assignee")]
    pub assignee: String,
    pub parent: Option<String>,
    pub matter: Option<String>,
    pub target_date: Option<String>,
    pub due: Option<i64>,
    pub due_date: Option<String>,
    /// not set by hand: a hand-set deadline has none
    pub due_quote: Option<String>,
    pub remind_at: Option<i64>,
    pub snooze_until: Option<i64>,
    pub pri: i64,
    pub star: bool,
    pub recur: Option<String>,
}

impl Default for TodoFields {
    fn default() -> Self {
        Self {
            text: String::new(),
            kind: String::new(),
            assignee: default_assignee(),
            parent: None,
            matter: None,
            target_date: None,
            due: None,
            due_date: None,
            due_quote: None,
            remind_at: None,
            snooze_until: None,
            pri: 0,
            star: false,
            recur: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TodoFilter {
    /// all when empty
    pub states: Vec<String>,
    pub kind: Option<String>,
    pub assignee: Option<String>,
    /// only the children of this goal
    pub parent: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoWaitRow {
    pub todo_id: String,
    pub kind: String,
    pub r#ref: String,
    pub since: i64,
}

#[derive(Debug, Clone, Default)]
pub struct TodoSyncMeta<'a> {
    pub connection: Option<&'a str>,
    pub dedupe_key: Option<&'a str>,
    pub candidate_type: Option<&'a str>,
    pub link: Option<&'a str>,
    pub link_label: Option<&'a str>,
    pub closed_label: Option<&'a str>,
    pub upstream_state: Option<steve_types::UpstreamState>,
    pub requester: Option<&'a str>,
}

#[derive(Serialize)]
pub struct Todo {
    pub id: String,
    pub state: String,
    pub item_id: Option<String>,
    pub origin: steve_types::TodoOrigin,
    pub writer: String,
    pub created: i64,
    pub updated: i64,
    pub closed: Option<i64>,
    pub due_kind: Option<String>,
    pub block_event: Option<String>,
    pub inferred_kind: Option<steve_types::InferredTodoKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_connection: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_dedupe_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_link: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_link_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_closed_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_state: Option<steve_types::UpstreamState>,
    pub sync_detached: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requester: Option<String>,
    #[serde(skip)]
    pub owner: String,
    #[serde(flatten)]
    pub fields: TodoFields,
}

pub struct TodoInput<'a> {
    pub ws: &'a str,
    pub owner: &'a str,
    pub fields: &'a TodoFields,
    pub origin: steve_types::TodoOrigin,
    pub writer: &'a str,
    pub packet: Option<&'a str>,
    pub inferred_kind: Option<steve_types::InferredTodoKind>,
    pub sync: TodoSyncMeta<'a>,
    pub now: i64,
}

const EDITABLE: [&str; 15] = [
    "text",
    "kind",
    "parent_id",
    "matter_id",
    "target_date",
    "due",
    "due_date",
    "due_quote",
    "remind_at",
    "snooze_until",
    "pri",
    "star",
    "recur",
    "due_kind",
    "assignee",
];

fn read_fields(r: &Row<'_>) -> Result<TodoFields> {
    Ok(TodoFields {
        text: r.get(0)?,
        kind: r.get(1)?,
        assignee: r.get(14)?,
        parent: r.get(2)?,
        matter: r.get(3)?,
        target_date: r.get(4)?,
        due: r.get(5)?,
        due_date: r.get(6)?,
        due_quote: r.get(7)?,
        remind_at: r.get(8)?,
        snooze_until: r.get(9)?,
        pri: r.get(10)?,
        star: r.get(11)?,
        recur: r.get(12)?,
    })
}

fn field_values(f: &TodoFields) -> [Value; 15] {
    let due_kind = if f.due.is_some() {
        Some("time")
    } else {
        f.due_date.as_ref().map(|_| "date")
    };
    let assignee = if f.assignee.trim().is_empty() {
        "owner"
    } else {
        f.assignee.as_str()
    };
    [
        f.text.as_str().into(),
        f.kind.as_str().into(),
        f.parent.as_deref().into(),
        f.matter.as_deref().into(),
        f.target_date.as_deref().into(),
        f.due.into(),
        f.due_date.as_deref().into(),
        f.due_quote.as_deref().into(),
        f.remind_at.into(),
        f.snooze_until.into(),
        f.pri.into(),
        i64::from(f.star).into(),
        f.recur.as_deref().into(),
        due_kind.into(),
        assignee.into(),
    ]
}

fn decode_origin(
    kind: &str,
    by: Option<String>,
    source_ref: Option<String>,
    parent_id: Option<String>,
) -> Result<steve_types::TodoOrigin> {
    match kind {
        "requested" => {
            let raw_by = by.ok_or_else(|| {
                crate::StoreError::Conflict("requested todo missing origin_by".into())
            })?;
            let requester = raw_by.parse::<steve_types::TodoRequester>().map_err(|e| {
                crate::StoreError::Conflict(format!("invalid todos.origin_by: {e}"))
            })?;
            Ok(steve_types::TodoOrigin::Requested { by: requester })
        }
        "inferred" => {
            let raw_ref = source_ref.ok_or_else(|| {
                crate::StoreError::Conflict("inferred todo missing origin_source_ref".into())
            })?;
            let parsed: steve_types::SourceRef = serde_json::from_str(&raw_ref).map_err(|e| {
                crate::StoreError::Conflict(format!("invalid todos.origin_source_ref: {e}"))
            })?;
            Ok(steve_types::TodoOrigin::Inferred {
                source: Box::new(parsed),
            })
        }
        "derived" => {
            let parent = parent_id.filter(|s| !s.trim().is_empty()).ok_or_else(|| {
                crate::StoreError::Conflict("derived todo missing origin_parent_id".into())
            })?;
            Ok(steve_types::TodoOrigin::Derived { parent })
        }
        other => Err(crate::StoreError::Conflict(format!(
            "invalid todos.origin_kind: {other}"
        ))),
    }
}

fn todo_row(r: &Row<'_>) -> Result<Todo> {
    let raw_inferred: Option<String> = r.get(24)?;
    let inferred_kind = raw_inferred
        .as_deref()
        .map(|s| {
            steve_types::InferredTodoKind::parse(s).ok_or_else(|| {
                crate::StoreError::Conflict(format!("invalid todos.inferred_kind: {s}"))
            })
        })
        .transpose()?;
    let origin_kind: String = r.get(25)?;
    let origin_by: Option<String> = r.get(26)?;
    let origin_source_ref: Option<String> = r.get(27)?;
    let origin_parent_id: Option<String> = r.get(28)?;
    let origin = decode_origin(&origin_kind, origin_by, origin_source_ref, origin_parent_id)?;
    let raw_upstream: Option<String> = r.get(35)?;
    let upstream_state = raw_upstream
        .as_deref()
        .map(|s| {
            s.parse::<steve_types::UpstreamState>().map_err(|e| {
                crate::StoreError::Conflict(format!("invalid todos.upstream_state: {e}"))
            })
        })
        .transpose()?;
    let sync_detached: i64 = r.get(36)?;
    Ok(Todo {
        id: r.get(15)?,
        state: r.get(16)?,
        item_id: r.get(17)?,
        origin,
        writer: r.get(18)?,
        created: r.get(19)?,
        updated: r.get(20)?,
        closed: r.get(21)?,
        due_kind: r.get(13)?,
        block_event: r.get(22)?,
        inferred_kind,
        source_connection: r.get(29)?,
        source_dedupe_key: r.get(30)?,
        candidate_type: r.get(31)?,
        source_link: r.get(32)?,
        source_link_label: r.get(33)?,
        source_closed_label: r.get(34)?,
        upstream_state,
        sync_detached: sync_detached != 0,
        requester: r.get(37)?,
        owner: r.get(23)?,
        fields: read_fields(r)?,
    })
}

fn in_workspace(ws: &str) -> SelectStatement {
    Query::select()
        .from("todos")
        .and_where(Expr::col("workspace_id").eq(ws))
        .take()
}

fn full(ws: &str) -> SelectStatement {
    in_workspace(ws)
        .columns(EDITABLE)
        .columns([
            "id",
            "state",
            "item_id",
            "writer",
            "created",
            "updated",
            "closed",
            "block_event",
            "owner",
            "inferred_kind",
            "origin_kind",
            "origin_by",
            "origin_source_ref",
            "origin_parent_id",
            "source_connection",
            "source_dedupe_key",
            "source_candidate_type",
            "source_link",
            "source_link_label",
            "source_closed_label",
            "upstream_state",
            "sync_detached",
            "requester",
        ])
        .take()
}

fn owned(ws: &str, user: &str) -> SelectStatement {
    in_workspace(ws)
        .and_where(Expr::col("owner").eq(user))
        .take()
}

fn key(ws: &str, id: &str) -> Expr {
    Expr::col("workspace_id").eq(ws).and(Expr::col("id").eq(id))
}

fn edit(ws: &str, id: &str, now: i64) -> UpdateStatement {
    Query::update()
        .table("todos")
        .and_where(key(ws, id))
        .value("updated", now)
        .take()
}

impl<C: Read> Todos<'_, C> {
    pub fn get(&mut self, ws: &str, id: &str) -> Result<Option<Todo>> {
        self.0
            .one(full(ws).and_where(Expr::col("id").eq(id)), todo_row)
    }

    pub fn find_by_source_dedupe(
        &mut self,
        ws: &str,
        owner: &str,
        source_connection: &str,
        dedupe_key: &str,
    ) -> Result<Option<Todo>> {
        self.0.one(
            full(ws)
                .and_where(Expr::col("owner").eq(owner))
                .and_where(Expr::col("source_connection").eq(source_connection))
                .and_where(Expr::col("source_dedupe_key").eq(dedupe_key))
                .limit(1),
            todo_row,
        )
    }

    /// Open `asked_me` inferred to-dos belonging to `owner` referencing conversation `conv_key`
    /// and not `sync_detached`. Callers compare `reply_at` against referenced source message
    /// timestamps (falling back to `created`).
    pub fn open_asked_me_for_conv(
        &mut self,
        ws: &str,
        owner: &str,
        conv_key: &str,
    ) -> Result<Vec<Todo>> {
        let mut ref_exists = Query::select();
        ref_exists
            .column(("todo_refs", "todo_id"))
            .from("todo_refs")
            .and_where(Expr::col(("todo_refs", "todo_id")).equals(("todos", "id")))
            .and_where(Expr::col(("todo_refs", "conv")).eq(conv_key));
        self.0.all(
            full(ws)
                .and_where(Expr::col("owner").eq(owner))
                .and_where(Expr::col("origin_kind").eq("inferred"))
                .and_where(Expr::col("source_candidate_type").eq("asked_me"))
                .and_where(Expr::col("state").eq("open"))
                .and_where(Expr::col("sync_detached").eq(0_i64))
                .and_where(Expr::exists(ref_exists))
                .order_by("created", Order::Asc),
            todo_row,
        )
    }

    pub fn list_all_in_workspace(&mut self, ws: &str, limit: usize) -> Result<Vec<Todo>> {
        self.0.all(
            full(ws)
                .order_by("created", Order::Desc)
                .limit(limit.clamp(1, 1000) as u64),
            todo_row,
        )
    }

    pub fn owner(&mut self, ws: &str, id: &str) -> Result<Option<String>> {
        self.0.one(
            in_workspace(ws)
                .column("owner")
                .and_where(Expr::col("id").eq(id)),
            |r| r.get(0),
        )
    }

    pub fn has_children(&mut self, id: &str) -> Result<bool> {
        Ok(self
            .0
            .one(
                Query::select()
                    .column("id")
                    .from("todos")
                    .and_where(Expr::col("parent_id").eq(id))
                    .limit(1),
                |_| Ok(()),
            )?
            .is_some())
    }

    pub fn children(&mut self, ws: &str, id: &str) -> Result<Vec<(String, Option<String>)>> {
        self.0.all(
            in_workspace(ws)
                .columns(["state", "item_id"])
                .and_where(Expr::col("parent_id").eq(id))
                .order_by("created", Order::Asc),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }

    pub fn list(&mut self, ws: &str, owner: &str, f: &TodoFilter) -> Result<Vec<Todo>> {
        let mut q = full(ws);
        q.and_where(Expr::col("owner").eq(owner));
        if !f.states.is_empty() {
            q.and_where(Expr::col("state").is_in(f.states.iter().map(String::as_str)));
        }
        if let Some(kind) = &f.kind {
            q.and_where(Expr::col("kind").eq(kind.as_str()));
        }
        if let Some(assignee) = &f.assignee {
            q.and_where(Expr::col("assignee").eq(assignee.as_str()));
        }
        if let Some(parent) = &f.parent {
            q.and_where(Expr::col("parent_id").eq(parent.as_str()));
        }
        let date = self.0.db().dialect().local_date(Expr::col("due"));
        self.0.all(
            q.order_by_expr(Expr::col("state").ne("open"), Order::Asc)
                .order_by_expr(
                    Expr::col("due")
                        .is_null()
                        .and(Expr::col("due_date").is_null()),
                    Order::Asc,
                )
                .order_by_expr(
                    Func::coalesce([Expr::col("due_date"), date]).into(),
                    Order::Asc,
                )
                .order_by_expr(Expr::col("due").is_null(), Order::Asc)
                .order_by("due", Order::Asc)
                .order_by("created", Order::Desc)
                .limit(f.limit.clamp(1, 500) as u64),
            todo_row,
        )
    }

    pub fn sources(&mut self, id: &str) -> Result<Vec<(String, String)>> {
        self.0.all(
            Query::select()
                .columns(["conv", "message_id"])
                .from("todo_refs")
                .and_where(Expr::col("todo_id").eq(id))
                .order_by("rowid", Order::Asc),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }

    pub fn parties(&mut self, id: &str) -> Result<Vec<String>> {
        self.0.all(
            Query::select()
                .column("party_id")
                .from("todo_parties")
                .and_where(Expr::col("todo_id").eq(id)),
            |r| r.get(0),
        )
    }

    pub fn agenda(&mut self, ws: &str, user: &str) -> Result<Vec<Todo>> {
        self.0.all(
            full(ws)
                .and_where(Expr::col("owner").eq(user))
                .and_where(Expr::col("state").eq("open"))
                .and_where(Expr::col("kind").eq("todo"))
                .and_where(Expr::col("assignee").eq("owner"))
                .order_by("star", Order::Desc)
                .order_by("pri", Order::Desc)
                .order_by_expr(
                    Func::coalesce([Expr::col("due_date"), Expr::value("")]).into(),
                    Order::Asc,
                )
                .order_by_expr(
                    Func::coalesce([Expr::col("due"), Expr::value(0_i64)]).into(),
                    Order::Asc,
                )
                .order_by("created", Order::Asc),
            todo_row,
        )
    }

    pub fn goals(&mut self, ws: &str, user: &str) -> Result<Vec<(String, String, String)>> {
        self.0.all(
            owned(ws, user)
                .columns(["id", "text", "target_date"])
                .and_where(Expr::col("state").eq("open"))
                .and_where(Expr::col("kind").eq("goal"))
                .and_where(Expr::col("assignee").eq("owner"))
                .and_where(Expr::col("target_date").is_not_null())
                .order_by("target_date", Order::Asc)
                .order_by("created", Order::Asc),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
    }

    pub fn steve_goals(&mut self, ws: &str, user: &str) -> Result<Vec<Todo>> {
        self.0.all(
            full(ws)
                .and_where(Expr::col("owner").eq(user))
                .and_where(Expr::col("kind").eq("goal"))
                .and_where(Expr::col("assignee").eq("steve"))
                .order_by_expr(Expr::col("state").ne("open"), Order::Asc)
                .order_by("created", Order::Desc),
            todo_row,
        )
    }

    pub fn active_steve_goal_count(&mut self, ws: &str, user: &str) -> Result<usize> {
        let count: i64 = self
            .0
            .one(
                owned(ws, user)
                    .expr(Func::count(Expr::col("id")))
                    .and_where(Expr::col("state").eq("open"))
                    .and_where(Expr::col("kind").eq("goal"))
                    .and_where(Expr::col("assignee").eq("steve")),
                |r| r.get(0),
            )?
            .unwrap_or(0);
        Ok(std::cmp::Ord::max(count, 0) as usize)
    }

    pub fn step_count(&mut self, ws: &str, goal_id: &str) -> Result<usize> {
        let count: i64 = self
            .0
            .one(
                in_workspace(ws)
                    .expr(Func::count(Expr::col("id")))
                    .and_where(Expr::col("parent_id").eq(goal_id)),
                |r| r.get(0),
            )?
            .unwrap_or(0);
        Ok(std::cmp::Ord::max(count, 0) as usize)
    }

    pub fn steve_steps_of_goal(&mut self, ws: &str, goal_id: &str) -> Result<Vec<Todo>> {
        self.0.all(
            full(ws)
                .and_where(Expr::col("parent_id").eq(goal_id))
                .order_by("created", Order::Asc)
                .order_by("id", Order::Asc),
            todo_row,
        )
    }

    pub fn waits(&mut self, todo_id: &str) -> Result<Vec<TodoWaitRow>> {
        self.0.all(
            Query::select()
                .columns(["todo_id", "kind", "ref", "since"])
                .from("todo_waits")
                .and_where(Expr::col("todo_id").eq(todo_id))
                .order_by("since", Order::Asc)
                .order_by("kind", Order::Asc)
                .order_by("ref", Order::Asc),
            |r| {
                Ok(TodoWaitRow {
                    todo_id: r.get(0)?,
                    kind: r.get(1)?,
                    r#ref: r.get(2)?,
                    since: r.get(3)?,
                })
            },
        )
    }

    pub fn waits_for_ids(&mut self, todo_ids: &[String]) -> Result<Vec<TodoWaitRow>> {
        if todo_ids.is_empty() {
            return Ok(Vec::new());
        }
        self.0.all(
            Query::select()
                .columns(["todo_id", "kind", "ref", "since"])
                .from("todo_waits")
                .and_where(Expr::col("todo_id").is_in(todo_ids.iter().map(String::as_str)))
                .order_by("since", Order::Asc)
                .order_by("kind", Order::Asc)
                .order_by("ref", Order::Asc),
            |r| {
                Ok(TodoWaitRow {
                    todo_id: r.get(0)?,
                    kind: r.get(1)?,
                    r#ref: r.get(2)?,
                    since: r.get(3)?,
                })
            },
        )
    }

    pub fn steps_watching_item(&mut self, ws: &str, item_id: &str) -> Result<Vec<Todo>> {
        let mut by_wait: Vec<String> = self.0.all(
            Query::select()
                .column("todo_id")
                .from("todo_waits")
                .and_where(Expr::col("kind").eq("item"))
                .and_where(Expr::col("ref").eq(item_id)),
            |r| r.get(0),
        )?;
        let linked_goals: Vec<String> = self.0.all(
            Query::select()
                .column("object_id")
                .from("links")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("subject_type").eq("item"))
                .and_where(Expr::col("subject_id").eq(item_id))
                .and_where(Expr::col("predicate").eq("part_of"))
                .and_where(Expr::col("object_type").eq("todo")),
            |r| r.get(0),
        )?;
        by_wait.retain(|s| !s.is_empty());
        let mut cond = Expr::col("item_id").eq(item_id);
        if !by_wait.is_empty() {
            cond = cond.or(Expr::col("id").is_in(by_wait.iter().map(String::as_str)));
        }
        if !linked_goals.is_empty() {
            cond = cond.or(Expr::col("id").is_in(linked_goals.iter().map(String::as_str)));
        }
        self.0.all(
            full(ws)
                .and_where(Expr::col("assignee").eq("steve"))
                .and_where(Expr::col("state").eq("open"))
                .and_where(cond)
                .order_by("created", Order::Asc),
            todo_row,
        )
    }

    pub fn steps_watching_decision(
        &mut self,
        ws: &str,
        decision_id: &str,
        item_id: Option<&str>,
    ) -> Result<Vec<Todo>> {
        let mut ids: Vec<String> = self.0.all(
            Query::select()
                .column("todo_id")
                .from("todo_waits")
                .and_where(Expr::col("kind").eq("decision"))
                .and_where(Expr::col("ref").eq(decision_id)),
            |r| r.get(0),
        )?;
        if let Some(item_id) = item_id {
            let item_wait_ids: Vec<String> = self.0.all(
                Query::select()
                    .column("todo_id")
                    .from("todo_waits")
                    .and_where(Expr::col("kind").eq("item"))
                    .and_where(Expr::col("ref").eq(item_id)),
                |r| r.get(0),
            )?;
            ids.extend(item_wait_ids);
        }
        let mut cond = Expr::col("id").is_in(ids.iter().map(String::as_str));
        if let Some(item_id) = item_id {
            if ids.is_empty() {
                cond = Expr::col("item_id").eq(item_id);
            } else {
                cond = cond.or(Expr::col("item_id").eq(item_id));
            }
        } else if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.0.all(
            full(ws)
                .and_where(Expr::col("assignee").eq("steve"))
                .and_where(Expr::col("state").eq("open"))
                .and_where(cond)
                .order_by("created", Order::Asc),
            todo_row,
        )
    }

    pub fn steps_watching_party(&mut self, ws: &str, party_id: &str) -> Result<Vec<Todo>> {
        let ids: Vec<String> = self.0.all(
            Query::select()
                .column("todo_id")
                .from("todo_waits")
                .and_where(Expr::col("kind").eq("party"))
                .and_where(Expr::col("ref").eq(party_id)),
            |r| r.get(0),
        )?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.0.all(
            full(ws)
                .and_where(Expr::col("assignee").eq("steve"))
                .and_where(Expr::col("state").eq("open"))
                .and_where(Expr::col("id").is_in(ids.iter().map(String::as_str)))
                .order_by("created", Order::Asc),
            todo_row,
        )
    }

    pub fn steps_watching_source(&mut self, ws: &str, source_ref_json: &str) -> Result<Vec<Todo>> {
        let ids: Vec<String> = self.0.all(
            Query::select()
                .column("todo_id")
                .from("todo_waits")
                .and_where(Expr::col("kind").eq("source"))
                .and_where(Expr::col("ref").eq(source_ref_json)),
            |r| r.get(0),
        )?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.0.all(
            full(ws)
                .and_where(Expr::col("assignee").eq("steve"))
                .and_where(Expr::col("state").eq("open"))
                .and_where(Expr::col("id").is_in(ids.iter().map(String::as_str)))
                .order_by("created", Order::Asc),
            todo_row,
        )
    }

    pub fn has_party_reply_since(&mut self, ws: &str, party_id: &str, since: i64) -> Result<bool> {
        Ok(self
            .0
            .one(
                Query::select()
                    .column("id")
                    .from("chan_messages")
                    .and_where(Expr::col("workspace_id").eq(ws))
                    .and_where(Expr::col("direction").eq("in"))
                    .and_where(Expr::col("sender_party_id").eq(party_id))
                    .and_where(Expr::col("created").gt(since))
                    .limit(1),
                |_| Ok(()),
            )?
            .is_some())
    }

    pub fn member_wait_durations_ms(
        &mut self,
        ws: &str,
        owner: &str,
        limit: usize,
    ) -> Result<Vec<i64>> {
        self.0.all(
            Query::select()
                .expr(Expr::col(("t", "closed")).sub(Expr::col(("w", "since"))))
                .from_as("todo_waits", "w")
                .join_as(
                    sea_query::JoinType::InnerJoin,
                    "todos",
                    "t",
                    Expr::col(("t", "id")).equals(("w", "todo_id")),
                )
                .and_where(Expr::col(("t", "workspace_id")).eq(ws))
                .and_where(Expr::col(("t", "owner")).eq(owner))
                .and_where(Expr::col(("t", "closed")).is_not_null())
                .and_where(Expr::col(("t", "closed")).gt(Expr::col(("w", "since"))))
                .order_by(("t", "closed"), Order::Desc)
                .limit(limit.clamp(1, 500) as u64),
            |r| r.get(0),
        )
    }
}

impl Todos<'_, W<'_>> {
    pub fn insert(&mut self, t: TodoInput<'_>) -> Result<String> {
        self.insert_inner(t, false)?
            .ok_or_else(|| crate::StoreError::Rejected("todo insert produced no row".into()))
    }

    /// Inserts a to-do, returning `Ok(None)` instead of an error if a concurrent writer hits a
    /// `UNIQUE` index such as `todos_source_dedupe` (safe inside PostgreSQL transactions without
    /// aborting them).
    pub fn insert_if_not_deduped(&mut self, t: TodoInput<'_>) -> Result<Option<String>> {
        self.insert_inner(t, true)
    }

    fn insert_inner(&mut self, t: TodoInput<'_>, ignore_conflict: bool) -> Result<Option<String>> {
        t.origin.validate().map_err(crate::StoreError::Rejected)?;
        let origin_kind = t.origin.kind_str();
        let origin_by = t.origin.requester().map(steve_types::TodoRequester::as_str);
        let origin_source_ref = match t.origin.source_ref() {
            Some(src) => Some(serde_json::to_string(src)?),
            None => None,
        };
        let origin_parent_id = t.origin.parent_id().map(str::to_owned);
        let default_conn = t.origin.source_ref().map(|s| s.connection_key().to_owned());
        let source_connection = t.sync.connection.or(default_conn.as_deref());
        let id = crate::uid("td");
        let mut q = Query::insert();
        q.into_table("todos")
            .columns(EDITABLE.into_iter().chain([
                "id",
                "workspace_id",
                "owner",
                "origin_kind",
                "origin_by",
                "origin_source_ref",
                "origin_parent_id",
                "source_connection",
                "source_dedupe_key",
                "source_candidate_type",
                "source_link",
                "source_link_label",
                "source_closed_label",
                "upstream_state",
                "sync_detached",
                "requester",
                "writer",
                "packet_id",
                "inferred_kind",
                "created",
                "updated",
            ]))
            .values_panic(
                field_values(t.fields).into_iter().map(Expr::value).chain([
                    id.as_str().into(),
                    t.ws.into(),
                    t.owner.into(),
                    origin_kind.into(),
                    origin_by.into(),
                    origin_source_ref.as_deref().into(),
                    origin_parent_id.as_deref().into(),
                    source_connection.into(),
                    t.sync.dedupe_key.into(),
                    t.sync.candidate_type.into(),
                    t.sync.link.into(),
                    t.sync.link_label.into(),
                    t.sync.closed_label.into(),
                    t.sync
                        .upstream_state
                        .map(steve_types::UpstreamState::as_str)
                        .into(),
                    0_i64.into(),
                    t.sync.requester.into(),
                    t.writer.into(),
                    t.packet.into(),
                    t.inferred_kind.map(|k| k.as_str()).into(),
                    t.now.into(),
                    t.now.into(),
                ]),
            );
        if ignore_conflict {
            q.on_conflict(OnConflict::new().do_nothing().to_owned());
        }
        let changed = self.0.exec(&q)?;
        Ok((changed > 0).then_some(id))
    }

    pub fn set_writer(&mut self, ws: &str, id: &str, writer: &str, now: i64) -> Result<bool> {
        let mut q = edit(ws, id, now);
        q.value("writer", writer);
        Ok(self.0.exec(&q)? != 0)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_from_upstream_open(
        &mut self,
        ws: &str,
        id: &str,
        text: Option<&str>,
        due: Option<i64>,
        due_date: Option<&str>,
        link: Option<&str>,
        link_label: Option<&str>,
        requester: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        let mut q = edit(ws, id, now);
        q.value("upstream_state", steve_types::UpstreamState::Open.as_str());
        if let Some(text) = text {
            q.value("text", text);
        }
        if let Some(due) = due {
            q.value("due", due).value("due_kind", "time");
        } else if let Some(due_date) = due_date {
            q.value("due_date", due_date).value("due_kind", "date");
        }
        if let Some(link) = link {
            q.value("source_link", link);
        }
        if let Some(link_label) = link_label {
            q.value("source_link_label", link_label);
        }
        if let Some(requester) = requester {
            q.value("requester", requester);
        }
        Ok(self.0.exec(&q)? != 0)
    }

    pub fn set_upstream_state(
        &mut self,
        ws: &str,
        id: &str,
        upstream: steve_types::UpstreamState,
        closed_label: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        let mut q = edit(ws, id, now);
        q.value("upstream_state", upstream.as_str());
        if let Some(label) = closed_label {
            q.value("source_closed_label", label);
        }
        Ok(self.0.exec(&q)? != 0)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn close_from_upstream(
        &mut self,
        ws: &str,
        id: &str,
        state: &str,
        writer: &str,
        upstream: steve_types::UpstreamState,
        closed_label: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        let mut q = edit(ws, id, now);
        q.value("state", state)
            .value("writer", writer)
            .value("upstream_state", upstream.as_str())
            .value("source_closed_label", closed_label)
            .value("closed", now)
            .and_where(Expr::col("state").eq("open"))
            .and_where(Expr::col("sync_detached").eq(0_i64));
        Ok(self.0.exec(&q)? != 0)
    }

    pub fn set_sync_detached(
        &mut self,
        ws: &str,
        id: &str,
        detached: bool,
        now: i64,
    ) -> Result<bool> {
        let mut q = edit(ws, id, now);
        q.value("sync_detached", i64::from(detached));
        Ok(self.0.exec(&q)? != 0)
    }

    pub fn change_fields(&mut self, ws: &str, id: &str, f: &TodoFields, now: i64) -> Result<()> {
        self.0.exec(
            edit(ws, id, now).values(
                EDITABLE
                    .into_iter()
                    .zip(field_values(f))
                    .map(|(field, value)| (field, Expr::value(value))),
            ),
        )?;
        Ok(())
    }

    pub fn set_state(
        &mut self,
        ws: &str,
        id: &str,
        state: &str,
        item: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        self.set_state_with_writer(ws, id, state, item, None, now)
    }

    pub fn set_state_with_writer(
        &mut self,
        ws: &str,
        id: &str,
        state: &str,
        item: Option<&str>,
        writer: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        let mut q = edit(ws, id, now);
        q.value("state", state)
            .value("item_id", item)
            .value("closed", (state != "open").then_some(now));
        if let Some(writer) = writer {
            q.value("writer", writer);
        }
        if state == "open" || writer.is_some_and(|w| !w.starts_with("source:")) {
            q.value("source_closed_label", Option::<&str>::None);
        }
        Ok(self.0.exec(&q)? != 0)
    }

    pub fn add_wait(&mut self, todo_id: &str, kind: &str, r#ref: &str, since: i64) -> Result<bool> {
        let changed = self.0.exec(
            Query::insert()
                .into_table("todo_waits")
                .columns(["todo_id", "kind", "ref", "since"])
                .values_panic([todo_id.into(), kind.into(), r#ref.into(), since.into()])
                .on_conflict(
                    OnConflict::columns(["todo_id", "kind", "ref"])
                        .do_nothing()
                        .to_owned(),
                ),
        )?;
        Ok(changed != 0)
    }

    pub fn remove_wait(&mut self, todo_id: &str, kind: &str, r#ref: &str) -> Result<bool> {
        Ok(self.0.exec(
            Query::delete()
                .from_table("todo_waits")
                .and_where(Expr::col("todo_id").eq(todo_id))
                .and_where(Expr::col("kind").eq(kind))
                .and_where(Expr::col("ref").eq(r#ref)),
        )? != 0)
    }

    pub fn clear_waits(&mut self, todo_id: &str) -> Result<()> {
        self.0.exec(
            Query::delete()
                .from_table("todo_waits")
                .and_where(Expr::col("todo_id").eq(todo_id)),
        )?;
        Ok(())
    }

    pub fn replace_waits(&mut self, todo_id: &str, waits: &[(String, String, i64)]) -> Result<()> {
        self.clear_waits(todo_id)?;
        for (kind, r#ref, since) in waits {
            self.add_wait(todo_id, kind, r#ref, *since)?;
        }
        Ok(())
    }

    pub fn add_source(&mut self, id: &str, conv: &str, message: &str) -> Result<()> {
        self.0.exec(
            Query::insert()
                .into_table("todo_refs")
                .columns(["todo_id", "conv", "message_id"])
                .values_panic([id.into(), conv.into(), message.into()])
                .on_conflict(
                    OnConflict::columns(["todo_id", "conv", "message_id"])
                        .do_nothing()
                        .to_owned(),
                ),
        )?;
        Ok(())
    }

    pub fn add_party(&mut self, id: &str, party: &str) -> Result<()> {
        self.0.exec(
            Query::insert()
                .into_table("todo_parties")
                .columns(["todo_id", "party_id"])
                .values_panic([id.into(), party.into()])
                .on_conflict(
                    OnConflict::columns(["todo_id", "party_id"])
                        .do_nothing()
                        .to_owned(),
                ),
        )?;
        Ok(())
    }

    pub fn remove(&mut self, ws: &str, id: &str) -> Result<bool> {
        Ok(self
            .0
            .exec(Query::delete().from_table("todos").and_where(key(ws, id)))?
            != 0)
    }
}
