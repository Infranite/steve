use crate::base::{ObjRef, Viewer, Visibility};
use crate::{MailSources, Members, Read, Result};
use sea_query::{Expr, ExprTrait, Func, JoinType, Order, Query, SelectStatement};

pub struct References<'a, C>(pub &'a mut C);
pub struct ItemEvidence<'a, C>(pub &'a mut C);
pub struct SessionEvidence<'a, C>(pub &'a mut C);
pub struct MessageEvidence<'a, C>(pub &'a mut C);
pub struct FileReads<'a, C>(pub &'a mut C);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRef {
    pub id: String,
    pub name: String,
    /// True when the project is bound to a git repository (`projects.kind == "git"` with a path).
    pub has_repo: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRef {
    pub id: String,
    pub full_name: String,
    /// Linked `projects.id`, verified to reside in the same workspace.
    pub project_id: Option<String>,
}

/// Deterministically matches a repository subject `key` against workspace `repos`.
///
/// Matches exact `id` first. Otherwise, strictly when `key` contains `'/'`, matches `full_name`
/// ASCII case-insensitively and returns `Some` only when exactly one row matches. Bare repository
/// names without `'/'` and empty or whitespace-padded keys always return `None`.
pub fn match_repo_ref<'a>(repos: &'a [RepoRef], key: &str) -> Option<&'a RepoRef> {
    if key.is_empty() || key.trim() != key {
        return None;
    }
    if let Some(exact) = repos.iter().find(|repo| repo.id == key) {
        return Some(exact);
    }
    if !key.contains('/') {
        return None;
    }
    let mut matches = repos
        .iter()
        .filter(|repo| repo.full_name.eq_ignore_ascii_case(key));
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

const REPO_NAME_AMBIGUITY_LIMIT: u64 = 2;

fn repo_select(ws: &str) -> SelectStatement {
    Query::select()
        .column(("r", "id"))
        .column(("r", "full_name"))
        .column(("p", "id"))
        .from_as("gh_repos", "r")
        .join_as(
            JoinType::LeftJoin,
            "projects",
            "p",
            Expr::col(("p", "id"))
                .equals(("r", "project_id"))
                .and(Expr::col(("p", "workspace_id")).equals(("r", "workspace_id"))),
        )
        .and_where(Expr::col(("r", "workspace_id")).eq(ws))
        .take()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    pub id: String,
    pub workspace_id: String,
    pub sha256: String,
    pub name: String,
    pub mime: String,
    pub size: i64,
}

pub struct CompletionCard {
    pub kind: String,
    pub question: String,
    pub draft: String,
    pub status: String,
    pub result: serde_json::Value,
}

fn entity(kind: &str) -> Option<(&'static str, &'static str)> {
    match kind {
        "party" => Some(("parties", "name")),
        "item" => Some(("items", "title")),
        "bot" => Some(("bots", "name")),
        "project" => Some(("projects", "name")),
        "space" => Some(("spaces", "name")),
        "matter" => Some(("matters", "title")),
        "persona" => Some(("personas", "name")),
        _ => None,
    }
}

fn by_id(table: &'static str, id: &str) -> SelectStatement {
    Query::select()
        .from(table)
        .and_where(Expr::col("id").eq(id))
        .take()
}

impl<C: Read> References<'_, C> {
    pub fn exists(&mut self, viewer: &Viewer, target: &ObjRef) -> Result<bool> {
        Ok(self.in_workspace(viewer, target)?.is_some())
    }

    pub fn in_workspace(&mut self, viewer: &Viewer, target: &ObjRef) -> Result<Option<String>> {
        match target.kind.as_str() {
            "me" => Ok((target.id == viewer.user || target.id == "me").then(|| "我".into())),
            "mail_thread" => Ok(MailSources(self.0)
                .thread(&viewer.ws, &target.id)?
                .filter(|thread| thread.visible_to(viewer))
                .map(|thread| thread.subject)),
            _ => self.name_in_workspace(&viewer.ws, target),
        }
    }

    /// Resolves a display name for `target` strictly scoped to workspace `ws`.
    /// Returns `None` for viewer-gated kinds such as `mail_thread`.
    pub fn name_in_workspace(&mut self, ws: &str, target: &ObjRef) -> Result<Option<String>> {
        if target.kind == "me" {
            return Ok((target.id == "me").then(|| "我".into()));
        }
        if target.kind == "bot" {
            let q = Query::select()
                .column(("b", "name"))
                .from_as("bots", "b")
                .join_as(
                    JoinType::InnerJoin,
                    "bot_workspaces",
                    "w",
                    Expr::col(("w", "bot_id")).equals(("b", "id")),
                )
                .and_where(Expr::col(("w", "workspace_id")).eq(ws))
                .and_where(Expr::col(("b", "id")).eq(target.id.as_str()))
                .take();
            return self.0.one(&q, |r| r.get(0));
        }
        if target.kind == "repo" {
            return Ok(self
                .repo_in_workspace(ws, &target.id)?
                .map(|repo| repo.full_name));
        }
        let Some((table, column)) = entity(&target.kind) else {
            return Ok(None);
        };
        self.0.one(
            by_id(table, &target.id)
                .column(column)
                .and_where(Expr::col("workspace_id").eq(ws)),
            |r| r.get(0),
        )
    }

    pub fn name(&mut self, target: &ObjRef) -> Result<Option<String>> {
        if target.kind == "me" {
            return Ok(Some("我".into()));
        }
        let Some((table, column)) = entity(&target.kind) else {
            return Ok(None);
        };
        self.0
            .one(by_id(table, &target.id).column(column), |r| r.get(0))
    }

    pub fn scope_exists(&mut self, ws: &str, visibility: &Visibility) -> Result<bool> {
        let (table, column, id) = match visibility {
            Visibility::Workspace | Visibility::Private => return Ok(true),
            Visibility::Team(id) => ("team_details", "party_id", id),
            Visibility::Space(id) => ("spaces", "id", id),
        };
        Ok(self
            .0
            .one(
                Query::select()
                    .column(column)
                    .from(table)
                    .and_where(Expr::col("workspace_id").eq(ws))
                    .and_where(Expr::col(column).eq(id.as_str())),
                |_| Ok(()),
            )?
            .is_some())
    }

    pub fn counted_in(&mut self, ws: &str, kind: &str, id: &str) -> Result<bool> {
        let table = match kind {
            "session" => "sessions",
            "chat" => "messages",
            "draft" => "mail_drafts",
            "flow" => "flow_runs",
            _ => return Ok(false),
        };
        Ok(self
            .0
            .one(
                by_id(table, id)
                    .column("id")
                    .and_where(Expr::col("workspace_id").eq(ws)),
                |_| Ok(()),
            )?
            .is_some())
    }

    /// Lists GitHub repositories in `ws` with `project_id` verified to belong to `ws`.
    pub fn repos_in_workspace(&mut self, ws: &str) -> Result<Vec<RepoRef>> {
        let mut q = repo_select(ws);
        q.order_by(("r", "full_name"), Order::Asc)
            .order_by(("r", "id"), Order::Asc);
        self.0.all(&q, |r| {
            Ok(RepoRef {
                id: r.get(0)?,
                full_name: r.get(1)?,
                project_id: r.get(2)?,
            })
        })
    }

    /// Resolves a single repository in `ws` by exact `id` or unambiguous ASCII case-insensitive
    /// `owner/name` via [`match_repo_ref`].
    pub fn repo_in_workspace(&mut self, ws: &str, key: &str) -> Result<Option<RepoRef>> {
        if key.is_empty() || key.trim() != key {
            return Ok(None);
        }
        let mut by_id_q = repo_select(ws);
        by_id_q
            .and_where(Expr::col(("r", "id")).eq(key))
            .limit(REPO_NAME_AMBIGUITY_LIMIT);
        let by_id = self.0.all(&by_id_q, |r| {
            Ok(RepoRef {
                id: r.get(0)?,
                full_name: r.get(1)?,
                project_id: r.get(2)?,
            })
        })?;
        if let Some(found) = match_repo_ref(&by_id, key) {
            return Ok(Some(found.clone()));
        }
        if !key.contains('/') {
            return Ok(None);
        }
        let mut by_name_q = repo_select(ws);
        by_name_q
            .and_where(
                Expr::from(Func::lower(Expr::col(("r", "full_name")))).eq(key.to_ascii_lowercase()),
            )
            .limit(REPO_NAME_AMBIGUITY_LIMIT);
        let by_name = self.0.all(&by_name_q, |r| {
            Ok(RepoRef {
                id: r.get(0)?,
                full_name: r.get(1)?,
                project_id: r.get(2)?,
            })
        })?;
        Ok(match_repo_ref(&by_name, key).cloned())
    }

    pub fn projects(&mut self, ws: &str) -> Result<Vec<ProjectRef>> {
        self.0.all(
            Query::select()
                .columns(["id", "name", "kind", "path"])
                .from("projects")
                .and_where(Expr::col("workspace_id").eq(ws))
                .order_by("name", Order::Asc)
                .order_by("id", Order::Asc),
            |r| {
                let kind: String = r.get(2)?;
                let path: String = r.get(3)?;
                Ok(ProjectRef {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    has_repo: kind == "git" && !path.trim().is_empty(),
                })
            },
        )
    }

    pub fn party_kind(&mut self, ws: &str, id: &str) -> Result<Option<String>> {
        self.0.one(
            Query::select()
                .column("type")
                .from("parties")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("id").eq(id)),
            |r| r.get(0),
        )
    }

    pub fn bot_names(&mut self, ids: &[&str]) -> Result<std::collections::HashMap<String, String>> {
        let mut out = std::collections::HashMap::new();
        for chunk in ids.chunks(500) {
            out.extend(
                self.0.all(
                    Query::select()
                        .columns(["id", "name"])
                        .from("bots")
                        .and_where(Expr::col("id").is_in(chunk.iter().copied())),
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?,
            );
        }
        Ok(out)
    }

    pub fn bots(&mut self, ws: &str) -> Result<Vec<(String, String)>> {
        self.0.all(
            Query::select()
                .columns([("b", "id"), ("b", "name")])
                .from_as("bots", "b")
                .join_as(
                    JoinType::InnerJoin,
                    "bot_workspaces",
                    "w",
                    Expr::col(("w", "bot_id")).equals(("b", "id")),
                )
                .and_where(Expr::col(("w", "workspace_id")).eq(ws))
                .order_by(("b", "name"), Order::Asc)
                .order_by(("b", "id"), Order::Asc),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }
}

impl<C: Read> Members<'_, C> {
    pub fn count(&mut self, ws: &str) -> Result<i64> {
        Ok(self
            .raw()
            .one(
                Query::select()
                    .expr(Func::count(Expr::col("user_id")))
                    .from("workspace_members")
                    .and_where(Expr::col("workspace_id").eq(ws)),
                |r| r.get(0),
            )?
            .unwrap_or(0))
    }

    pub fn first(&mut self, ws: &str) -> Result<Option<String>> {
        let owner = Expr::col("role").eq(Expr::Constant(crate::WORKSPACE_OWNER_ROLE.into()));
        self.raw().one(
            Query::select()
                .column("user_id")
                .from("workspace_members")
                .and_where(Expr::col("workspace_id").eq(ws))
                .order_by_expr(owner, Order::Desc)
                .order_by("created", Order::Asc)
                .order_by("user_id", Order::Asc)
                .limit(1),
            |r| r.get(0),
        )
    }
}

impl<C: Read> ItemEvidence<'_, C> {
    pub fn header(&mut self, id: &str) -> Result<Option<(String, String, Option<String>, i64)>> {
        self.0.one(
            by_id("items", id).columns(["workspace_id", "title", "cwd", "updated"]),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
    }

    pub fn project_id(&mut self, id: &str) -> Result<Option<String>> {
        Ok(self
            .0
            .one(by_id("items", id).column("project_id"), |r| {
                r.get::<Option<String>>(0)
            })?
            .flatten())
    }

    pub fn goals(&mut self, id: &str) -> Result<Vec<String>> {
        self.0.all(
            Query::select()
                .column("text")
                .from("item_goals")
                .and_where(Expr::col("item_id").eq(id))
                .order_by("version", Order::Asc),
            |r| r.get(0),
        )
    }

    pub fn user_text(&mut self, id: &str) -> Result<Vec<String>> {
        self.0.all(
            Query::select()
                .column("text")
                .from("timeline")
                .and_where(Expr::col("item_id").eq(id))
                .and_where(Expr::col("kind").eq("me"))
                .order_by("id", Order::Asc),
            |r| r.get(0),
        )
    }

    pub fn outputs(&mut self, id: &str) -> Result<Vec<(String, String, Option<String>)>> {
        self.0.all(
            Query::select()
                .columns(["kind", "title", "location"])
                .from("artifacts")
                .and_where(Expr::col("item_id").eq(id))
                .order_by("created", Order::Asc)
                .order_by("id", Order::Asc),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
    }

    pub fn completion_cards(&mut self, item: &str) -> Result<Vec<CompletionCard>> {
        self.0.all(
            Query::select()
                .columns(["kind", "question", "draft", "status", "result"])
                .from("decisions")
                .and_where(Expr::col("item_id").eq(item))
                .order_by("created", Order::Asc)
                .order_by("id", Order::Asc),
            |row| {
                let result = row
                    .get::<Option<String>>(4)?
                    .and_then(|raw| serde_json::from_str(&raw).ok())
                    .unwrap_or_default();
                Ok(CompletionCard {
                    kind: row.get(0)?,
                    question: row.get(1)?,
                    draft: row.get(2)?,
                    status: row.get(3)?,
                    result,
                })
            },
        )
    }

    pub fn requester(&mut self, ws: &str, id: &str) -> Result<Option<String>> {
        let requester = self
            .0
            .one(
                by_id("items", id)
                    .column("requested_by")
                    .and_where(Expr::col("workspace_id").eq(ws)),
                |r| r.get::<Option<String>>(0),
            )?
            .flatten();
        let Some(requester) = requester else {
            return Ok(None);
        };
        Ok(Members::new(self.0)
            .role(ws, &requester)?
            .map(|_| requester))
    }

    pub fn creator(&mut self, ws: &str, id: &str) -> Result<Option<String>> {
        let q = Query::select()
            .column(("a", "actor"))
            .from_as("audit", "a")
            .join_as(
                JoinType::InnerJoin,
                "workspace_members",
                "m",
                Expr::col(("m", "user_id"))
                    .equals(("a", "actor"))
                    .and(Expr::col(("m", "workspace_id")).equals(("a", "workspace_id"))),
            )
            .and_where(Expr::col(("a", "workspace_id")).eq(ws))
            .and_where(Expr::col(("a", "action")).eq("item.create"))
            .and_where(Expr::col(("a", "target")).eq(id))
            .order_by(("a", "id"), Order::Asc)
            .limit(1)
            .take();
        self.0.one(&q, |r| r.get(0))
    }

    pub fn latest_goal(&mut self, id: &str) -> Result<Option<String>> {
        self.0.one(
            Query::select()
                .column("text")
                .from("item_goals")
                .and_where(Expr::col("item_id").eq(id))
                .order_by("version", Order::Desc)
                .limit(1),
            |r| r.get(0),
        )
    }

    pub fn projects(&mut self, ws: &str) -> Result<Vec<(String, String)>> {
        self.0.all(
            Query::select()
                .columns(["id", "project_id"])
                .from("items")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("project_id").is_not_null()),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }

    pub fn linked_parties(&mut self, ws: &str, id: &str) -> Result<Vec<String>> {
        self.0.all(
            Query::select()
                .column("object_id")
                .from("links")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("subject_type").eq("item"))
                .and_where(Expr::col("subject_id").eq(id))
                .and_where(Expr::col("object_type").eq("party"))
                .order_by("created", Order::Asc),
            |r| r.get(0),
        )
    }
}

impl<C: Read> SessionEvidence<'_, C> {
    pub fn item_scope(&mut self, session: &str) -> Result<Option<(String, String)>> {
        self.0.one(
            by_id("sessions", session)
                .columns(["workspace_id", "item_id"])
                .and_where(Expr::col("item_id").is_not_null()),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
    }

    pub fn cost_for_items(&mut self, ws: &str, items: &[String]) -> Result<f64> {
        let mut cost = 0.0;
        for batch in items.chunks(500) {
            cost += self
                .0
                .one(
                    Query::select()
                        .expr(Func::sum(Expr::col("cost")))
                        .from("sessions")
                        .and_where(Expr::col("workspace_id").eq(ws))
                        .and_where(Expr::col("item_id").is_in(batch.iter().map(String::as_str))),
                    |row| row.get::<Option<f64>>(0),
                )?
                .flatten()
                .unwrap_or(0.0);
        }
        Ok(cost)
    }

    pub fn latest(&mut self, item: &str) -> Result<Option<String>> {
        self.0.one(
            Query::select()
                .column("id")
                .from("sessions")
                .and_where(Expr::col("item_id").eq(item))
                .order_by("no", Order::Desc)
                .order_by("created", Order::Desc)
                .order_by("rowid", Order::Desc)
                .limit(1),
            |r| r.get(0),
        )
    }

    pub fn item_bot(&mut self, id: &str) -> Result<Option<(Option<String>, Option<String>)>> {
        self.0
            .one(by_id("sessions", id).columns(["item_id", "bot_id"]), |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
    }
}

impl<C: Read> MessageEvidence<'_, C> {
    pub fn in_range(
        &mut self,
        ws: &str,
        space: &str,
        from: i64,
        to: i64,
    ) -> Result<Vec<(String, String, i64)>> {
        self.0.all(
            Query::select()
                .columns(["author", "text", "created"])
                .from("messages")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("space").eq(space))
                .and_where(Expr::col("created").gte(from))
                .and_where(Expr::col("created").lt(to))
                .order_by("created", Order::Asc)
                .order_by("id", Order::Asc),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
    }
}

impl<C: Read> FileReads<'_, C> {
    pub fn in_workspace(&mut self, ws: &str, id: &str) -> Result<Option<FileInfo>> {
        self.0.one(
            by_id("files", id)
                .columns(["id", "workspace_id", "sha256", "name", "mime", "size"])
                .and_where(Expr::col("workspace_id").eq(ws)),
            |r| {
                Ok(FileInfo {
                    id: r.get(0)?,
                    workspace_id: r.get(1)?,
                    sha256: r.get(2)?,
                    name: r.get(3)?,
                    mime: r.get(4)?,
                    size: r.get(5)?,
                })
            },
        )
    }
}

impl MessageEvidence<'_, crate::W<'_>> {
    pub fn add(
        &mut self,
        ws: &str,
        author: &str,
        text: &str,
        item_id: Option<&str>,
        meta: &serde_json::Value,
        space: &str,
    ) -> Result<String> {
        let id = crate::uid("msg");
        let statement = crate::repo::message_statement(
            self.0.dialect(),
            &id,
            ws,
            author,
            text,
            item_id,
            meta,
            space,
        )?;
        self.0.exec(&statement)?;
        self.0.emit(steve_types::DomainEvent::from(
            steve_types::WorkEvent::Message {
                space: space.into(),
                ws: ws.into(),
                id: id.clone().into(),
            },
        ));
        Ok(id)
    }
}

impl<C: Read> SessionEvidence<'_, C> {
    pub fn workdir(&mut self, ws: &str, session: &str) -> Result<Option<(String, Option<String>)>> {
        self.0.one(
            Query::select()
                .from("sessions")
                .columns(["cwd", "item_id"])
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("id").eq(session)),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{References, match_repo_ref};
    use crate::base::{ObjRef, Viewer};
    use crate::contract::{ProjectRows, connections};
    use crate::{NoPublisher, Store};

    #[test]
    fn name_in_workspace_isolates_tenants_and_private_kinds() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("refs.sqlite3"), NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        store
            .write_locked(|c| {
                c.execute_batch(
                    "INSERT INTO workspaces(id, name, created) VALUES ('ws_other', 'Other WS', 1);
                     INSERT INTO parties(id, workspace_id, type, name, status, created_by, created, updated)
                       VALUES ('pt_a', 'default', 'team', 'Platform Team', 'active', 'u1', 1, 1),
                              ('pt_b', 'ws_other', 'team', 'Secret Other Team', 'active', 'u2', 1, 1);
                     INSERT INTO projects(id, workspace_id, name, path, kind, archived, created, updated)
                       VALUES ('prj_a', 'default', 'Alpha', '/tmp/a', 'dir', 0, 1, 1),
                              ('prj_arch', 'default', 'Archived Alpha', '/tmp/aa', 'dir', 1, 1, 1),
                              ('prj_b', 'ws_other', 'Secret Beta', '/tmp/b', 'dir', 0, 1, 1);",
                )?;
                Ok(())
            })
            .unwrap();

        store
            .read(|r| {
                assert_eq!(
                    References(r).name_in_workspace("default", &ObjRef::new("party", "pt_a"))?,
                    Some("Platform Team".to_string())
                );
                assert_eq!(
                    References(r).name_in_workspace("default", &ObjRef::new("party", "pt_b"))?,
                    None
                );
                assert_eq!(
                    References(r).name_in_workspace("default", &ObjRef::new("project", "prj_a"))?,
                    Some("Alpha".to_string())
                );
                assert_eq!(
                    References(r).name_in_workspace("default", &ObjRef::new("project", "prj_b"))?,
                    None
                );
                assert_eq!(
                    References(r).name_in_workspace("default", &ObjRef::new("me", "me"))?,
                    Some("我".to_string())
                );
                assert_eq!(
                    References(r).name_in_workspace("default", &ObjRef::new("me", "other"))?,
                    None
                );
                assert_eq!(
                    References(r)
                        .name_in_workspace("default", &ObjRef::new("mail_thread", "mt_1"))?,
                    None
                );
                assert_eq!(
                    ProjectRows(r).active_name("default", "prj_a")?,
                    Some("Alpha".to_string())
                );
                assert_eq!(ProjectRows(r).active_name("default", "prj_arch")?, None);
                assert_eq!(ProjectRows(r).active_name("default", "prj_b")?, None);
                Ok::<_, crate::StoreError>(())
            })
            .unwrap();
    }

    #[test]
    fn active_space_enterprise_org_parties_filters_connections_strictly() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("space_orgs.sqlite3"), NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        store
            .write(|w| crate::Systems(w).upsert_declared("lark", "Lark", "feishu", 1))
            .unwrap();
        store
            .write_locked(|c| {
                c.execute_batch(
                    "INSERT INTO workspaces(id, name, created) VALUES ('ws_other', 'Other', 1);
                     INSERT INTO spaces(id, workspace_id, system_id, kind, external_id, name, created, updated)
                       VALUES ('sp_1', 'default', 'lark', 'group', 'ext_1', 'Room', 1, 1);
                     INSERT INTO parties(id, workspace_id, type, name, status, created_by, created, updated)
                       VALUES ('org_ok', 'default', 'org', 'Acme Corp', 'active', 'u1', 1, 1),
                              ('org_err', 'default', 'org', 'Beta Corp', 'active', 'u1', 1, 1),
                              ('org_personal', 'default', 'org', 'Personal Bogus', 'active', 'u1', 1, 1),
                              ('org_left', 'default', 'org', 'Departed Corp', 'active', 'u1', 1, 1),
                              ('org_paused', 'default', 'org', 'Paused Corp', 'active', 'u1', 1, 1),
                              ('org_reauth', 'default', 'org', 'Reauth Corp', 'active', 'u1', 1, 1),
                              ('org_revoked', 'default', 'org', 'Revoked Corp', 'active', 'u1', 1, 1),
                              ('org_other_ws', 'ws_other', 'org', 'Other WS Corp', 'active', 'u2', 1, 1),
                              ('   ', 'default', 'org', 'Blank ID Corp', 'active', 'u1', 1, 1);
                     INSERT INTO accounts(id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated)
                       VALUES ('acc_ok', 'default', 'lark', 'im', 'org_ok', 'bot', 'h1', 'h1', 'connect', 1, 1),
                              ('acc_err', 'default', 'lark', 'im', 'org_err', 'bot', 'h2', 'h2', 'connect', 1, 1),
                              ('acc_personal', 'default', 'lark', 'im', 'org_personal', 'personal', 'h3', 'h3', 'connect', 1, 1),
                              ('acc_left', 'default', 'lark', 'im', 'org_left', 'bot', 'h4', 'h4', 'connect', 1, 1),
                              ('acc_paused', 'default', 'lark', 'im', 'org_paused', 'bot', 'h5', 'h5', 'connect', 1, 1),
                              ('acc_reauth', 'default', 'lark', 'im', 'org_reauth', 'bot', 'h6', 'h6', 'connect', 1, 1),
                              ('acc_revoked', 'default', 'lark', 'im', 'org_revoked', 'bot', 'h7', 'h7', 'connect', 1, 1),
                              ('acc_other_ws', 'ws_other', 'lark', 'im', 'org_other_ws', 'bot', 'h8', 'h8', 'connect', 1, 1),
                              ('acc_blank', 'default', 'lark', 'im', 'org_ok', 'bot', 'h9', 'h9', 'connect', 1, 1);
                     INSERT INTO connections(id, workspace_id, account_id, adapter, auth, status, tenant_kind, org_party_id, created_by, created, updated)
                       VALUES ('cn_ok', 'default', 'acc_ok', 'feishu', 'oauth', 'ok', 'enterprise', 'org_ok', 'u1', 1, 1),
                              ('cn_err', 'default', 'acc_err', 'feishu', 'oauth', 'error', 'enterprise', 'org_err', 'u1', 1, 1),
                              ('cn_personal', 'default', 'acc_personal', 'feishu', 'oauth', 'ok', 'personal', 'org_personal', 'u1', 1, 1),
                              ('cn_left', 'default', 'acc_left', 'feishu', 'oauth', 'ok', 'enterprise', 'org_left', 'u1', 1, 1),
                              ('cn_paused', 'default', 'acc_paused', 'feishu', 'oauth', 'paused', 'enterprise', 'org_paused', 'u1', 1, 1),
                              ('cn_reauth', 'default', 'acc_reauth', 'feishu', 'oauth', 'reauth', 'enterprise', 'org_reauth', 'u1', 1, 1),
                              ('cn_revoked', 'default', 'acc_revoked', 'feishu', 'oauth', 'revoked', 'enterprise', 'org_revoked', 'u1', 1, 1),
                              ('cn_other_ws', 'ws_other', 'acc_other_ws', 'feishu', 'oauth', 'ok', 'enterprise', 'org_other_ws', 'u2', 1, 1),
                              ('cn_blank', 'default', 'acc_blank', 'feishu', 'oauth', 'ok', 'enterprise', '   ', 'u1', 1, 1);
                     INSERT INTO space_identities(space_id, connection_id, workspace_id, joined, ordinal, left_at)
                       VALUES ('sp_1', 'cn_ok', 'default', 1, 0, NULL),
                              ('sp_1', 'cn_err', 'default', 1, 1, NULL),
                              ('sp_1', 'cn_personal', 'default', 1, 2, NULL),
                              ('sp_1', 'cn_left', 'default', 1, 3, 99),
                              ('sp_1', 'cn_paused', 'default', 1, 4, NULL),
                              ('sp_1', 'cn_reauth', 'default', 1, 5, NULL),
                              ('sp_1', 'cn_revoked', 'default', 1, 6, NULL),
                              ('sp_1', 'cn_other_ws', 'default', 1, 7, NULL),
                              ('sp_1', 'cn_blank', 'default', 1, 8, NULL);",
                )?;
                Ok(())
            })
            .unwrap();

        let orgs = store
            .read(|r| connections::v2::active_space_enterprise_org_parties(r, "default", "sp_1"))
            .unwrap();
        assert_eq!(orgs, vec!["org_err".to_string(), "org_ok".to_string()]);
    }

    #[test]
    fn repo_references_match_deterministically_and_isolate_workspaces() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("repo_refs.sqlite3"), NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        store
            .write(|w| crate::Systems(w).upsert_declared("github", "GitHub", "github", 1))
            .unwrap();
        store
            .write_locked(|c| {
                c.execute_batch(
                    "INSERT INTO workspaces(id, name, created) VALUES ('ws_other', 'Other', 1);
                     INSERT INTO projects(id, workspace_id, name, path, kind, archived, created, updated)
                       VALUES ('prj_main', 'default', 'Main', '/tmp/main', 'git', 0, 1, 1),
                              ('prj_arch', 'default', 'Archived', '/tmp/arch', 'git', 1, 1, 1),
                              ('prj_other', 'ws_other', 'Foreign', '/tmp/other', 'git', 0, 1, 1);
                     INSERT INTO parties(id, workspace_id, type, name, status, created_by, created, updated)
                       VALUES ('pt_gh_1', 'default', 'org', 'Acme', 'active', 'u1', 1, 1),
                              ('pt_gh_2', 'ws_other', 'org', 'Other', 'active', 'u2', 1, 1);
                     INSERT INTO accounts(id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated)
                       VALUES ('acc_gh_1', 'default', 'github', 'git', 'pt_gh_1', 'bot', 'gh1', 'gh1', 'connect', 1, 1),
                              ('acc_gh_2', 'ws_other', 'github', 'git', 'pt_gh_2', 'bot', 'gh2', 'gh2', 'connect', 1, 1);
                     INSERT INTO connections(id, workspace_id, account_id, adapter, auth, status, created_by, created, updated)
                       VALUES ('cn_gh_1', 'default', 'acc_gh_1', 'github', 'oauth', 'ok', 'u1', 1, 1),
                              ('cn_gh_2', 'ws_other', 'acc_gh_2', 'github', 'oauth', 'ok', 'u2', 1, 1);
                     INSERT INTO gh_repos(id, workspace_id, connection_id, gh_id, owner, name, full_name, default_branch, private, project_id, created, updated)
                       VALUES ('ghr_widget', 'default', 'cn_gh_1', 101, 'acme', 'widget', 'acme/widget', 'main', 1, 'prj_main', 1, 1),
                              ('ghr_arch', 'default', 'cn_gh_1', 102, 'acme', 'old', 'acme/old', 'main', 1, 'prj_arch', 1, 1),
                              ('ghr_unbound', 'default', 'cn_gh_1', 103, 'acme', 'sandbox', 'acme/sandbox', 'main', 1, NULL, 1, 1),
                              ('ghr_cross_prj', 'default', 'cn_gh_1', 104, 'acme', 'cross', 'acme/cross', 'main', 1, 'prj_other', 1, 1),
                              ('ghr_dup_a', 'default', 'cn_gh_1', 105, 'acme', 'dup', 'acme/dup', 'main', 1, NULL, 1, 1),
                              ('ghr_dup_b', 'default', 'cn_gh_1', 106, 'Acme', 'Dup', 'Acme/Dup', 'main', 1, NULL, 1, 1),
                              ('ghr_foreign', 'ws_other', 'cn_gh_2', 201, 'otherorg', 'secret', 'otherorg/secret', 'main', 1, 'prj_other', 1, 1);",
                )?;
                Ok(())
            })
            .unwrap();

        let viewer = Viewer::bare("default", "u1");
        store
            .read(|r| -> crate::Result<()> {
                let mut refs = References(r);
                let all = refs.repos_in_workspace("default")?;
                assert_eq!(all.len(), 6);

                // Exact id match (including archived same-workspace project).
                let by_id = refs.repo_in_workspace("default", "ghr_widget")?.unwrap();
                assert_eq!(by_id.full_name, "acme/widget");
                assert_eq!(by_id.project_id.as_deref(), Some("prj_main"));
                assert_eq!(
                    match_repo_ref(&all, "ghr_widget").map(|x| x.id.as_str()),
                    Some("ghr_widget")
                );
                assert_eq!(
                    refs.name_in_workspace("default", &ObjRef::new("repo", "ghr_widget"))?,
                    Some("acme/widget".into())
                );
                let arch = refs.repo_in_workspace("default", "ghr_arch")?.unwrap();
                assert_eq!(arch.project_id.as_deref(), Some("prj_arch"));

                // Case-insensitive owner/name match returns stored full_name.
                let by_name = refs.repo_in_workspace("default", "ACME/Widget")?.unwrap();
                assert_eq!(by_name.id, "ghr_widget");
                assert_eq!(by_name.full_name, "acme/widget");
                assert_eq!(
                    refs.in_workspace(&viewer, &ObjRef::new("repo", "ACME/Widget"))?,
                    Some("acme/widget".into())
                );
                assert_eq!(
                    match_repo_ref(&all, "ACME/Widget").map(|x| x.id.as_str()),
                    Some("ghr_widget")
                );

                // Bare repository name without '/' never matches.
                assert!(refs.repo_in_workspace("default", "widget")?.is_none());
                assert!(match_repo_ref(&all, "widget").is_none());
                assert!(
                    refs.name_in_workspace("default", &ObjRef::new("repo", "widget"))?
                        .is_none()
                );

                // Empty or whitespace-padded keys never match.
                for padded in ["", "   ", " acme/widget", "acme/widget ", " ghr_widget "] {
                    assert!(
                        refs.repo_in_workspace("default", padded)?.is_none(),
                        "{padded:?}"
                    );
                    assert!(match_repo_ref(&all, padded).is_none(), "{padded:?}");
                }

                // Duplicate ASCII case-insensitive full_name fails closed by name, succeeds by id.
                assert!(refs.repo_in_workspace("default", "acme/dup")?.is_none());
                assert!(refs.repo_in_workspace("default", "ACME/DUP")?.is_none());
                assert!(match_repo_ref(&all, "acme/dup").is_none());
                assert_eq!(
                    refs.repo_in_workspace("default", "ghr_dup_a")?
                        .map(|x| x.full_name),
                    Some("acme/dup".into())
                );
                assert_eq!(
                    refs.repo_in_workspace("default", "ghr_dup_b")?
                        .map(|x| x.full_name),
                    Some("Acme/Dup".into())
                );

                // Cross-workspace repository id and full_name never resolve.
                assert!(refs.repo_in_workspace("default", "ghr_foreign")?.is_none());
                assert!(
                    refs.repo_in_workspace("default", "otherorg/secret")?
                        .is_none()
                );
                assert!(!refs.exists(&viewer, &ObjRef::new("repo", "ghr_foreign"))?);
                assert!(!refs.exists(&viewer, &ObjRef::new("repo", "otherorg/secret"))?);

                // Malformed cross-workspace project_id is stripped while keeping the repo full_name.
                let cross = refs.repo_in_workspace("default", "ghr_cross_prj")?.unwrap();
                assert_eq!(cross.full_name, "acme/cross");
                assert_eq!(cross.project_id, None);
                let cross_all = match_repo_ref(&all, "ghr_cross_prj").unwrap();
                assert_eq!(cross_all.full_name, "acme/cross");
                assert_eq!(cross_all.project_id, None);

                Ok(())
            })
            .unwrap();
    }
}
