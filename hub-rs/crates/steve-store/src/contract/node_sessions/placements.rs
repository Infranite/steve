//! Location facts used to route filesystem and workspace operations.

use sea_query::{Expr, ExprTrait, Func, JoinType, Order, Query, Values};
use steve_node_api::WorkspaceRef;

use crate::{Read, Result};

pub struct Directory {
    pub device: String,
    pub path: String,
    pub archived: bool,
}

pub fn project(r: &mut impl Read, id: &str) -> Result<Option<Directory>> {
    let Some(mut dir) = r.one(
        Query::select()
            .columns(["device_id", "path", "archived"])
            .from("projects")
            .and_where(Expr::col("id").eq(id)),
        |row| {
            Ok(Directory {
                device: row.get(0)?,
                path: row.get(1)?,
                archived: row.get(2)?,
            })
        },
    )?
    else {
        return Ok(None);
    };
    if dir.archived {
        return Ok(Some(dir));
    }
    // Prefer an active `directory` binding (`local` first, then remote) so projects bound across
    // multiple Nodes always route to their active binding directory.
    let bound: Option<(String, String)> = r.one(
        Query::select()
            .columns(["node_id", "path"])
            .from("project_node_bindings")
            .and_where(Expr::col("project_id").eq(id))
            .and_where(Expr::col("status").eq("active"))
            .and_where(Expr::col("mode").eq("directory"))
            .and_where(Expr::col("path").is_not_null())
            .and_where(Expr::col("path").ne(""))
            .order_by_expr(Expr::col("node_id").eq("local"), Order::Desc)
            .order_by("node_id", Order::Asc)
            .limit(1),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if let Some((node_id, path)) = bound {
        dir.device = if node_id == "local" {
            "hub".to_owned()
        } else {
            node_id
        };
        dir.path = path;
    }
    Ok(Some(dir))
}

fn archived_project() -> Expr {
    Func::coalesce([Expr::col(("p", "archived")), Expr::Constant(false.into())]).into()
}

pub fn session(r: &mut impl Read, id: &str) -> Result<Option<Directory>> {
    r.one(
        Query::select()
            .columns([("s", "device_id"), ("s", "cwd")])
            .expr(archived_project())
            .from_as("sessions", "s")
            .join_as(
                JoinType::LeftJoin,
                "items",
                "i",
                Expr::col(("i", "id")).eq(Expr::col(("s", "item_id"))),
            )
            .join_as(
                JoinType::LeftJoin,
                "projects",
                "p",
                Expr::col(("p", "id")).eq(Expr::col(("i", "project_id"))),
            )
            .and_where(Expr::col(("s", "id")).eq(id)),
        |row| {
            Ok(Directory {
                device: row.get(0)?,
                path: row.get(1)?,
                archived: row.get(2)?,
            })
        },
    )
}

pub struct Item {
    pub cwd: Option<String>,
    pub project: Option<String>,
    pub archived: bool,
}

pub fn item(r: &mut impl Read, id: &str) -> Result<Option<Item>> {
    r.one(
        Query::select()
            .columns([("i", "cwd"), ("i", "project_id")])
            .expr(archived_project())
            .from_as("items", "i")
            .join_as(
                JoinType::LeftJoin,
                "projects",
                "p",
                Expr::col(("p", "id")).eq(Expr::col(("i", "project_id"))),
            )
            .and_where(Expr::col(("i", "id")).eq(id)),
        |row| {
            Ok(Item {
                cwd: row.get(0)?,
                project: row.get(1)?,
                archived: row.get(2)?,
            })
        },
    )
}

pub fn bound(r: &mut impl Read, session: &str) -> Result<Option<WorkspaceRef>> {
    bound_workspace(
        r,
        Query::select()
            .columns([("r", "node_id"), ("r", "workspace_ref")])
            .from_as("runtime_sessions", "r")
            .and_where(Expr::col(("r", "session_id")).eq(session)),
    )
}

pub fn latest_bound(r: &mut impl Read, item: &str) -> Result<Option<WorkspaceRef>> {
    let order = r.db().dialect().insertion_order(Some("s"));
    bound_workspace(
        r,
        Query::select()
            .columns([("r", "node_id"), ("r", "workspace_ref")])
            .from_as("runtime_sessions", "r")
            .join_as(
                JoinType::InnerJoin,
                "sessions",
                "s",
                Expr::col(("s", "id")).eq(Expr::col(("r", "session_id"))),
            )
            .and_where(Expr::col(("s", "item_id")).eq(item))
            .order_by(("s", "created"), Order::Desc)
            .order_by_expr(order, Order::Desc)
            .limit(1),
    )
}

fn bound_workspace(
    r: &mut impl Read,
    q: &sea_query::SelectStatement,
) -> Result<Option<WorkspaceRef>> {
    let row: Option<(String, String)> = r.one(q, |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(row.and_then(|(node, raw)| {
        let workspace: WorkspaceRef = serde_json::from_str(&raw).ok()?;
        (workspace.node.as_str() == node).then_some(workspace)
    }))
}

pub struct KnowledgeSource {
    pub kind: String,
    pub path: Option<String>,
}

pub fn knowledge_source(r: &mut impl Read, id: &str) -> Result<Option<KnowledgeSource>> {
    let d = r.db().dialect();
    r.one(
        Query::select()
            .column("kind")
            .expr(d.json_field(Expr::col("config"), "path"))
            .from("kb_sources")
            .and_where(Expr::col("id").eq(id)),
        |row| {
            Ok(KnowledgeSource {
                kind: row.get(0)?,
                path: row.get(1)?,
            })
        },
    )
}

pub fn roots(r: &mut impl Read) -> Result<(Vec<String>, Vec<String>)> {
    let mut rw = Vec::new();
    r.db().query(
        "SELECT b.path FROM project_node_bindings b JOIN projects p ON p.id=b.project_id AND p.workspace_id=b.workspace_id
          WHERE p.archived=0 AND b.node_id='local' AND b.status='active' AND b.mode='directory'
            AND b.path IS NOT NULL AND b.path <> ''
         UNION SELECT s.cwd FROM sessions s LEFT JOIN items i ON i.id=s.item_id LEFT JOIN projects p ON p.id=i.project_id
          WHERE s.status<>'ended' AND s.readonly=0 AND s.source='Steve' AND s.device_id='hub'
            AND s.cwd <> ''
            AND NOT EXISTS (
              SELECT 1 FROM runtime_sessions rs WHERE rs.session_id=s.id AND rs.node_id<>'local'
            )
            AND (p.id IS NULL OR (p.archived=0 AND EXISTS (
              SELECT 1 FROM project_node_bindings b
               WHERE b.project_id=p.id AND b.workspace_id=p.workspace_id AND b.node_id='local' AND b.status='active' AND b.mode='directory'
            )))
         UNION SELECT i.cwd FROM items i LEFT JOIN projects p ON p.id=i.project_id
          WHERE i.cwd IS NOT NULL AND i.cwd <> ''
            AND (p.id IS NULL OR (p.archived=0 AND EXISTS (
              SELECT 1 FROM project_node_bindings b
               WHERE b.project_id=p.id AND b.workspace_id=p.workspace_id AND b.node_id='local' AND b.status='active' AND b.mode='directory'
            )))",
        &Values(vec![]),
        &mut |row| { rw.push(row.get(0)?); Ok(()) },
    )?;
    let d = r.db().dialect();
    let ro = r.all(
        Query::select()
            .expr(d.json_field(Expr::col("config"), "path"))
            .from("kb_sources")
            .and_where(Expr::col("kind").eq("folder"))
            .and_where(d.json_type(Expr::col("config"), "$.path").eq("text")),
        |row| row.get(0),
    )?;
    Ok((rw, ro))
}

pub enum Subject<'a> {
    Project(&'a str),
    Item(&'a str),
    Session(&'a str),
    KnowledgeSource(&'a str),
}

pub fn owner(r: &mut impl Read, subject: Subject<'_>) -> Result<Option<String>> {
    let (table, id) = match subject {
        Subject::Project(id) => ("projects", id),
        Subject::Item(id) => ("items", id),
        Subject::Session(id) => ("sessions", id),
        Subject::KnowledgeSource(id) => ("kb_sources", id),
    };
    r.one(
        Query::select()
            .column("workspace_id")
            .from(table)
            .and_where(Expr::col("id").eq(id)),
        |row| row.get(0),
    )
}
