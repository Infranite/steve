use std::collections::{BTreeMap, HashMap};

use crate::contract::decisions::{DecisionChange, DecisionRows};
use crate::{NewProject, Project, ProjectPatch, Read, Release, Result, StoreError, W, now, uid};
use sea_query::{Expr, ExprTrait, JoinType, OnConflict, Order, Query};
use serde_json::json;
use steve_types::{
    ConfigEvent, Millis, PROJECT_NODE_ACCESS_ALERT_SUBJECT, PROJECT_NODE_BINDING_PROPOSAL_SUBJECT,
    ProjectNodeAccessReason, ProjectNodeAccessStatus, ProjectNodeBinding, ProjectNodeBindingMode,
    ProjectNodeBindingStatus,
};

const BINDING_COLUMNS: [&str; 16] = [
    "project_id",
    "workspace_id",
    "node_id",
    "status",
    "mode",
    "path",
    "access_status",
    "access_reason",
    "access_detail",
    "verified_at",
    "next_check_at",
    "proposed_by",
    "proposed_reason",
    "decision_id",
    "created",
    "updated",
];

fn binding_from_row(r: &super::Row<'_>) -> Result<ProjectNodeBinding> {
    let status_raw: String = r.get(3)?;
    let status = ProjectNodeBindingStatus::parse(&status_raw).ok_or_else(|| {
        StoreError::Storage(format!("invalid project binding status: {status_raw}"))
    })?;
    let mode_raw: String = r.get(4)?;
    let mode = ProjectNodeBindingMode::parse(&mode_raw)
        .ok_or_else(|| StoreError::Storage(format!("invalid project binding mode: {mode_raw}")))?;
    let access_raw: String = r.get(6)?;
    let access_status = ProjectNodeAccessStatus::parse(&access_raw).ok_or_else(|| {
        StoreError::Storage(format!(
            "invalid project binding access_status: {access_raw}"
        ))
    })?;
    let access_reason = r.get::<Option<String>>(7)?.map(|raw| {
        ProjectNodeAccessReason::parse(&raw).unwrap_or(ProjectNodeAccessReason::Unknown)
    });
    Ok(ProjectNodeBinding {
        project_id: r.get::<String>(0)?.into(),
        workspace_id: r.get::<String>(1)?.into(),
        node_id: r.get::<String>(2)?.into(),
        status,
        mode,
        path: r.get(5)?,
        access_status,
        access_reason,
        access_detail: r.get(8)?,
        verified_at: r.get::<Option<i64>>(9)?.map(Millis),
        next_check_at: r.get::<Option<i64>>(10)?.map(Millis),
        proposed_by: r.get(11)?,
        proposed_reason: r.get(12)?,
        decision_id: r.get::<Option<String>>(13)?.map(Into::into),
        created: Millis(r.get(14)?),
        updated: Millis(r.get(15)?),
    })
}

/// Parameters for creating or updating one `(project_id, node_id)` binding row.
#[derive(Debug, Clone)]
pub struct UpsertProjectNodeBinding<'a> {
    pub project_id: &'a str,
    pub workspace_id: &'a str,
    pub node_id: &'a str,
    pub status: ProjectNodeBindingStatus,
    pub mode: ProjectNodeBindingMode,
    pub path: Option<&'a str>,
    pub access_status: ProjectNodeAccessStatus,
    pub access_reason: Option<ProjectNodeAccessReason>,
    pub access_detail: Option<&'a str>,
    pub verified_at: Option<i64>,
    pub next_check_at: Option<i64>,
    pub proposed_by: Option<&'a str>,
    pub proposed_reason: Option<&'a str>,
    pub decision_id: Option<&'a str>,
}

const PROJECT_COLUMNS: [&str; 18] = [
    "id",
    "workspace_id",
    "name",
    "description",
    "device_id",
    "path",
    "kind",
    "worktree",
    "default_bot",
    "release",
    "archived",
    "created",
    "updated",
    "remote_url",
    "default_branch",
    "review_skill_id",
    "pre_merge_checks",
    "build_artifact_paths",
];

fn project_from_row(r: &super::Row<'_>) -> Result<Project> {
    let release_raw: Option<String> = r.get(9)?;
    let release = match release_raw.as_deref() {
        None | Some("") => None,
        Some(raw) => serde_json::from_str::<Option<Release>>(raw)?,
    };
    let pre_merge_raw: Option<String> = r.get(16)?;
    let pre_merge_checks = match pre_merge_raw.as_deref().map(str::trim) {
        None | Some("") => Vec::new(),
        Some(raw) => serde_json::from_str(raw).map_err(|e| {
            StoreError::Storage(format!("corrupt project pre_merge_checks JSON: {e}"))
        })?,
    };
    let artifact_raw: Option<String> = r.get(17)?;
    let build_artifact_paths = match artifact_raw.as_deref().map(str::trim) {
        None | Some("") => Vec::new(),
        Some(raw) => serde_json::from_str(raw).map_err(|e| {
            StoreError::Storage(format!("corrupt project build_artifact_paths JSON: {e}"))
        })?,
    };
    Ok(Project {
        id: r.get(0)?,
        workspace_id: r.get(1)?,
        name: r.get(2)?,
        description: r.get(3)?,
        device_id: r.get(4)?,
        path: r.get(5)?,
        kind: r.get(6)?,
        worktree: r.get::<i64>(7)? != 0,
        default_bot: r.get(8)?,
        release,
        archived: r.get::<i64>(10)? != 0,
        created: r.get(11)?,
        updated: r.get(12)?,
        remote_url: r.get(13)?,
        default_branch: r.get(14)?,
        review_skill_id: r.get(15)?,
        pre_merge_checks,
        build_artifact_paths,
    })
}

/// Fetch one full [`Project`] row inside the caller's transaction or read snapshot.
pub fn get(c: &mut impl Read, id: &str) -> Result<Option<Project>> {
    c.one(
        Query::select()
            .columns(PROJECT_COLUMNS)
            .from("projects")
            .and_where(Expr::col("id").eq(id)),
        project_from_row,
    )
}

/// Create a project and its initial `active` `directory` binding (when `path` and `device_id`
/// specify a checkout) inside the caller's write transaction, emitting `ConfigEvent::Project`.
pub fn create_in(w: &mut W<'_>, ws: &str, p: &NewProject) -> Result<Project> {
    let (id, t) = (uid("prj"), now());
    let release = p.release.as_ref().map(crate::repo::to_json).transpose()?;
    let remote_url = p
        .remote_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let default_branch = p
        .default_branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let review_skill_id = p
        .review_skill_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let pre_merge_checks = crate::repo::to_json(&p.pre_merge_checks)?;
    let validated_artifact_paths = crate::validate_build_artifact_paths(&p.build_artifact_paths)
        .map_err(|msg| StoreError::Rejected(msg.to_string()))?;
    let build_artifact_paths = crate::repo::to_json(&validated_artifact_paths)?;
    w.exec(
        Query::insert()
            .into_table("projects")
            .columns([
                "id",
                "workspace_id",
                "name",
                "description",
                "device_id",
                "path",
                "kind",
                "worktree",
                "default_bot",
                "release",
                "remote_url",
                "default_branch",
                "review_skill_id",
                "pre_merge_checks",
                "build_artifact_paths",
                "created",
                "updated",
            ])
            .values_panic([
                id.as_str().into(),
                ws.into(),
                p.name.as_str().into(),
                p.description.as_str().into(),
                p.device_id.as_str().into(),
                p.path.as_str().into(),
                p.kind.as_str().into(),
                i64::from(p.worktree).into(),
                p.default_bot.as_deref().into(),
                release.as_deref().into(),
                remote_url.into(),
                default_branch.into(),
                review_skill_id.into(),
                pre_merge_checks.as_str().into(),
                build_artifact_paths.as_str().into(),
                t.into(),
                t.into(),
            ]),
    )?;
    if !p.path.is_empty()
        && let Some(node_id) = crate::types::project_checkout_node(&p.device_id)
    {
        w.exec(
            Query::insert()
                .into_table("project_node_bindings")
                .columns([
                    "project_id",
                    "workspace_id",
                    "node_id",
                    "status",
                    "mode",
                    "path",
                    "access_status",
                    "created",
                    "updated",
                ])
                .values_panic([
                    id.as_str().into(),
                    ws.into(),
                    node_id.into(),
                    ProjectNodeBindingStatus::Active.as_str().into(),
                    ProjectNodeBindingMode::Directory.as_str().into(),
                    p.path.as_str().into(),
                    ProjectNodeAccessStatus::Unknown.as_str().into(),
                    t.into(),
                    t.into(),
                ]),
        )?;
    }
    let created =
        get(w, &id)?.ok_or_else(|| StoreError::Storage("project missing after create".into()))?;
    w.emit(ConfigEvent::Project {
        ws: ws.into(),
        id: id.into(),
    });
    Ok(created)
}

/// Apply `p` to project `id` inside the caller's single SQL write transaction, recording the
/// revision row, synchronizing checkout bindings, superseding open decisions when archived or
/// cleared, invalidating `remote_git` bindings when target changes, and emitting
/// `ConfigEvent::Project`.
pub fn patch_in(w: &mut W<'_>, id: &str, p: &ProjectPatch, author: &str) -> Result<Project> {
    let cur = get(w, id)?.ok_or(StoreError::NotFound("没有这个项目"))?;
    let release: Option<Option<String>> = match &p.release {
        None => None,
        Some(None) => Some(None),
        Some(Some(r)) => Some(Some(crate::repo::to_json(r)?)),
    };
    let trimmed_opt = |v: &Option<Option<String>>| -> Option<Option<String>> {
        v.as_ref().map(|inner| {
            inner
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
    };
    let remote_url = trimmed_opt(&p.remote_url);
    let default_branch = trimmed_opt(&p.default_branch);
    let review_skill_id = trimmed_opt(&p.review_skill_id);
    let pre_merge_checks = p
        .pre_merge_checks
        .as_ref()
        .map(crate::repo::to_json)
        .transpose()?;
    let build_artifact_paths = match &p.build_artifact_paths {
        None => None,
        Some(paths) => {
            let validated = crate::validate_build_artifact_paths(paths)
                .map_err(|msg| StoreError::Rejected(msg.to_string()))?;
            Some(crate::repo::to_json(&validated)?)
        }
    };
    let ts = now();
    let mut upd = Query::update();
    upd.table("projects");
    let mut has_changes = false;
    if let Some(v) = &p.name {
        upd.value("name", v.as_str());
        has_changes = true;
    }
    if let Some(v) = &p.description {
        upd.value("description", v.as_str());
        has_changes = true;
    }
    if let Some(v) = &p.device_id {
        upd.value("device_id", v.as_str());
        has_changes = true;
    }
    if let Some(v) = &p.path {
        upd.value("path", v.as_str());
        has_changes = true;
    }
    if let Some(v) = &p.kind {
        upd.value("kind", v.as_str());
        has_changes = true;
    }
    if let Some(v) = p.worktree {
        upd.value("worktree", i64::from(v));
        has_changes = true;
    }
    if let Some(v) = &p.default_bot {
        upd.value("default_bot", v.as_deref());
        has_changes = true;
    }
    if let Some(v) = &release {
        upd.value("release", v.as_deref());
        has_changes = true;
    }
    if let Some(v) = p.archived {
        upd.value("archived", i64::from(v));
        has_changes = true;
    }
    if let Some(v) = &remote_url {
        upd.value("remote_url", v.as_deref());
        has_changes = true;
    }
    if let Some(v) = &default_branch {
        upd.value("default_branch", v.as_deref());
        has_changes = true;
    }
    if let Some(v) = &review_skill_id {
        upd.value("review_skill_id", v.as_deref());
        has_changes = true;
    }
    if let Some(v) = &pre_merge_checks {
        upd.value("pre_merge_checks", v.as_str());
        has_changes = true;
    }
    if let Some(v) = &build_artifact_paths {
        upd.value("build_artifact_paths", v.as_str());
        has_changes = true;
    }
    let mut cleared_node_id: Option<String> = None;
    if has_changes {
        upd.value("updated", ts).and_where(Expr::col("id").eq(id));
        w.exec(&upd)?;
        if let Some(new_path) = p.path.as_deref()
            && let Some(node_id) = crate::types::project_checkout_node(
                p.device_id.as_deref().unwrap_or(&cur.device_id),
            )
        {
            if new_path.is_empty() {
                w.exec(
                    Query::delete()
                        .from_table("project_node_bindings")
                        .and_where(Expr::col("project_id").eq(id))
                        .and_where(Expr::col("node_id").eq(node_id))
                        .and_where(
                            Expr::col("mode").eq(ProjectNodeBindingMode::Directory.as_str()),
                        ),
                )?;
                cleared_node_id = Some(node_id.to_owned());
            } else {
                w.exec(
                    Query::update()
                        .table("project_node_bindings")
                        .value("path", new_path)
                        .value("updated", ts)
                        .and_where(Expr::col("project_id").eq(id))
                        .and_where(Expr::col("node_id").eq(node_id))
                        .and_where(
                            Expr::col("mode").eq(ProjectNodeBindingMode::Directory.as_str()),
                        ),
                )?;
            }
        }
    }
    let rev_stmt =
        crate::contract::audit::revision_statement(&cur.workspace_id, "project", id, 0, p, author)?;
    w.exec(&rev_stmt)?;
    let updated =
        get(w, id)?.ok_or_else(|| StoreError::Storage("project missing after patch".into()))?;
    if let Some(node_id) = cleared_node_id.as_deref() {
        supersede_binding_decisions(
            w,
            &cur.workspace_id,
            id,
            node_id,
            None,
            "project_path_cleared",
            Some(author),
        )?;
    }
    if !cur.archived && p.archived == Some(true) {
        close_archived_project_decisions(w, &cur.workspace_id, id, Some(author))?;
    }
    if updated.remote_url != cur.remote_url || updated.default_branch != cur.default_branch {
        invalidate_remote_git_bindings_on_target_change(
            w,
            &cur.workspace_id,
            id,
            updated.remote_url.as_deref(),
            Some(author),
        )?;
    }
    w.emit(ConfigEvent::Project {
        ws: cur.workspace_id.into(),
        id: id.into(),
    });
    Ok(updated)
}

/// Active local directory path on `"local"` for `project_id`, if bound cleanly to the Hub Node.
pub fn active_local_directory_path(c: &mut impl Read, project_id: &str) -> Result<Option<String>> {
    c.one(
        Query::select()
            .column("path")
            .from("project_node_bindings")
            .and_where(Expr::col("project_id").eq(project_id))
            .and_where(Expr::col("node_id").eq("local"))
            .and_where(Expr::col("status").eq(ProjectNodeBindingStatus::Active.as_str()))
            .and_where(Expr::col("mode").eq(ProjectNodeBindingMode::Directory.as_str()))
            .and_where(Expr::col("path").is_not_null())
            .and_where(Expr::col("path").ne("")),
        |r| r.get(0),
    )
}

/// Batch lookup of active `"local"` `directory` binding paths for unarchived projects belonging
/// to `ws` whose IDs are in `project_ids`.
pub fn active_local_directory_paths(
    c: &mut impl Read,
    ws: &str,
    project_ids: &[String],
) -> Result<HashMap<String, String>> {
    if project_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, String)> = c.all(
        Query::select()
            .columns([("b", "project_id"), ("b", "path")])
            .from_as("project_node_bindings", "b")
            .join_as(
                JoinType::InnerJoin,
                "projects",
                "p",
                Expr::col(("p", "id"))
                    .eq(Expr::col(("b", "project_id")))
                    .and(Expr::col(("p", "workspace_id")).eq(Expr::col(("b", "workspace_id")))),
            )
            .and_where(Expr::col(("p", "workspace_id")).eq(ws))
            .and_where(Expr::col(("p", "archived")).eq(0_i64))
            .and_where(Expr::col(("b", "workspace_id")).eq(ws))
            .and_where(Expr::col(("b", "project_id")).is_in(project_ids.iter().map(String::as_str)))
            .and_where(Expr::col(("b", "node_id")).eq("local"))
            .and_where(Expr::col(("b", "status")).eq(ProjectNodeBindingStatus::Active.as_str()))
            .and_where(Expr::col(("b", "mode")).eq(ProjectNodeBindingMode::Directory.as_str()))
            .and_where(Expr::col(("b", "path")).is_not_null())
            .and_where(Expr::col(("b", "path")).ne("")),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(rows.into_iter().collect())
}

/// True when ANY non-archived project has an `active` or `invalid` `directory` binding on
/// `node_id` pointing at `path` (after trimming trailing slashes), used across post-commit cleanup
/// and rollback compensation so shared or surviving roots are never prematurely unregistered.
pub fn has_active_project_using_dir(c: &mut impl Read, node_id: &str, path: &str) -> Result<bool> {
    let target = path.trim_end_matches('/');
    if target.is_empty() {
        return Ok(false);
    }
    let rows: Vec<Option<String>> = c.all(
        Query::select()
            .column(("b", "path"))
            .from_as("project_node_bindings", "b")
            .join_as(
                JoinType::InnerJoin,
                "projects",
                "p",
                Expr::col(("p", "id"))
                    .eq(Expr::col(("b", "project_id")))
                    .and(Expr::col(("p", "workspace_id")).eq(Expr::col(("b", "workspace_id")))),
            )
            .and_where(Expr::col(("p", "archived")).eq(0_i64))
            .and_where(Expr::col(("b", "node_id")).eq(node_id))
            .and_where(Expr::col(("b", "mode")).eq(ProjectNodeBindingMode::Directory.as_str()))
            .and_where(Expr::col(("b", "status")).is_in([
                ProjectNodeBindingStatus::Active.as_str(),
                ProjectNodeBindingStatus::Invalid.as_str(),
            ]))
            .and_where(Expr::col(("b", "path")).is_not_null())
            .and_where(Expr::col(("b", "path")).ne("")),
        |r| r.get(0),
    )?;
    Ok(rows
        .into_iter()
        .flatten()
        .any(|p| p.trim_end_matches('/') == target))
}

/// Project ID in `ws` (other than `exclude_project_id`) owning an active directory binding or
/// matching `projects` directory for `(node_id, canonical_path)` with trailing slashes trimmed.
pub fn node_path_owner(
    c: &mut impl Read,
    ws: &str,
    node_id: &str,
    canonical_path: &str,
    exclude_project_id: Option<&str>,
) -> Result<Option<String>> {
    let target = canonical_path.trim_end_matches('/');
    if target.is_empty() {
        return Ok(None);
    }
    let mut proj_query = Query::select();
    proj_query
        .columns(["id", "path"])
        .from("projects")
        .and_where(Expr::col("workspace_id").eq(ws))
        .and_where(Expr::col("path").ne(""));
    if node_id == "local" {
        proj_query.and_where(Expr::col("device_id").is_in(["hub", "local"]));
    } else {
        proj_query.and_where(Expr::col("device_id").eq(node_id));
    }
    if let Some(exclude) = exclude_project_id {
        proj_query.and_where(Expr::col("id").ne(exclude));
    }
    let rows: Vec<(String, String)> = c.all(&proj_query, |r| Ok((r.get(0)?, r.get(1)?)))?;
    if let Some((pid, _)) = rows
        .into_iter()
        .find(|(_, p)| p.trim_end_matches('/') == target)
    {
        return Ok(Some(pid));
    }
    let mut bind_query = Query::select();
    bind_query
        .columns(["project_id", "path"])
        .from("project_node_bindings")
        .and_where(Expr::col("workspace_id").eq(ws))
        .and_where(Expr::col("node_id").eq(node_id))
        .and_where(Expr::col("mode").eq(ProjectNodeBindingMode::Directory.as_str()))
        .and_where(Expr::col("status").is_in([
            ProjectNodeBindingStatus::Active.as_str(),
            ProjectNodeBindingStatus::Invalid.as_str(),
        ]))
        .and_where(Expr::col("path").is_not_null());
    if let Some(exclude) = exclude_project_id {
        bind_query.and_where(Expr::col("project_id").ne(exclude));
    }
    let bound_rows: Vec<(String, Option<String>)> =
        c.all(&bind_query, |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(bound_rows
        .into_iter()
        .find(|(_, p)| {
            p.as_deref()
                .is_some_and(|raw| raw.trim_end_matches('/') == target)
        })
        .map(|(pid, _)| pid))
}

/// Active (non-archived) project ID in `ws` (excluding `exclude_project_id`) whose `remote_url`
/// matches `remote_url`.
pub fn active_remote_owner(
    c: &mut impl Read,
    ws: &str,
    remote_url: &str,
    exclude_project_id: Option<&str>,
) -> Result<Option<String>> {
    let target = remote_url.trim();
    if target.is_empty() {
        return Ok(None);
    }
    let mut q = Query::select();
    q.column("id")
        .from("projects")
        .and_where(Expr::col("workspace_id").eq(ws))
        .and_where(Expr::col("archived").eq(0_i64))
        .and_where(Expr::col("remote_url").eq(target))
        .limit(1);
    if let Some(exclude) = exclude_project_id {
        q.and_where(Expr::col("id").ne(exclude));
    }
    c.one(&q, |r| r.get(0))
}

/// All Node bindings for a workspace project, ordered with `"local"` first then by `node_id`.
pub fn bindings(c: &mut impl Read, ws: &str, project_id: &str) -> Result<Vec<ProjectNodeBinding>> {
    c.all(
        Query::select()
            .columns(BINDING_COLUMNS)
            .from("project_node_bindings")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("project_id").eq(project_id))
            .order_by_expr(Expr::col("node_id").eq("local"), Order::Desc)
            .order_by("node_id", Order::Asc),
        binding_from_row,
    )
}

/// One `(project_id, node_id)` binding in `ws` regardless of status.
pub fn binding(
    c: &mut impl Read,
    ws: &str,
    project_id: &str,
    node_id: &str,
) -> Result<Option<ProjectNodeBinding>> {
    c.one(
        Query::select()
            .columns(BINDING_COLUMNS)
            .from("project_node_bindings")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("project_id").eq(project_id))
            .and_where(Expr::col("node_id").eq(node_id)),
        binding_from_row,
    )
}

/// One `(project_id, node_id)` binding in `ws` only when its status is `active`.
pub fn active_binding(
    c: &mut impl Read,
    ws: &str,
    project_id: &str,
    node_id: &str,
) -> Result<Option<ProjectNodeBinding>> {
    c.one(
        Query::select()
            .columns(BINDING_COLUMNS)
            .from("project_node_bindings")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("project_id").eq(project_id))
            .and_where(Expr::col("node_id").eq(node_id))
            .and_where(Expr::col("status").eq(ProjectNodeBindingStatus::Active.as_str())),
        binding_from_row,
    )
}

/// Execution Node IDs with an `active` binding to `project_id` in `ws` (the authoritative
/// project-side set for `Bot Nodes ∩ Project Nodes` dispatch).
pub fn active_binding_nodes(c: &mut impl Read, ws: &str, project_id: &str) -> Result<Vec<String>> {
    c.all(
        Query::select()
            .column("node_id")
            .from("project_node_bindings")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("project_id").eq(project_id))
            .and_where(Expr::col("status").eq(ProjectNodeBindingStatus::Active.as_str()))
            .order_by_expr(Expr::col("node_id").eq("local"), Order::Desc)
            .order_by("node_id", Order::Asc),
        |r| r.get(0),
    )
}

/// Active binding Node IDs for `project_id` filtered to Nodes visible in `ws` (`"local"` plus
/// active remote Nodes from [`crate::node_directory::workspace_candidates`]).
/// Prevents leaking revoked, paused, or private remote Node IDs into shared-workspace prompts.
pub fn visible_active_binding_nodes(
    c: &mut impl Read,
    ws: &str,
    project_id: &str,
) -> Result<Vec<String>> {
    let mut allowed: std::collections::HashSet<String> =
        crate::node_directory::workspace_candidates(c, ws)?
            .into_iter()
            .map(|n| n.id)
            .collect();
    allowed.insert("local".to_owned());
    Ok(active_binding_nodes(c, ws, project_id)?
        .into_iter()
        .filter(|n| allowed.contains(n))
        .collect())
}

/// Active non-archived projects in `ws` grouped by bound execution `node_id`.
pub fn active_projects_by_node(
    c: &mut impl Read,
    ws: &str,
) -> Result<BTreeMap<String, Vec<(String, String)>>> {
    let rows: Vec<(String, String, String)> = c.all(
        Query::select()
            .columns([("b", "node_id"), ("p", "id"), ("p", "name")])
            .from_as("project_node_bindings", "b")
            .join_as(
                JoinType::InnerJoin,
                "projects",
                "p",
                Expr::col(("p", "id")).eq(Expr::col(("b", "project_id"))),
            )
            .and_where(Expr::col(("b", "workspace_id")).eq(ws))
            .and_where(Expr::col(("p", "workspace_id")).eq(ws))
            .and_where(Expr::col(("p", "archived")).eq(0_i64))
            .and_where(Expr::col(("b", "status")).eq(ProjectNodeBindingStatus::Active.as_str()))
            .order_by(("p", "name"), Order::Asc)
            .order_by(("p", "id"), Order::Asc),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let mut grouped: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (node_id, project_id, name) in rows {
        grouped.entry(node_id).or_default().push((project_id, name));
    }
    Ok(grouped)
}

fn preferred_active_directory_binding(
    c: &mut impl Read,
    ws: &str,
    project_id: &str,
) -> Result<Option<(String, String)>> {
    c.one(
        Query::select()
            .columns(["node_id", "path"])
            .from("project_node_bindings")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("project_id").eq(project_id))
            .and_where(Expr::col("status").eq(ProjectNodeBindingStatus::Active.as_str()))
            .and_where(Expr::col("mode").eq(ProjectNodeBindingMode::Directory.as_str()))
            .and_where(Expr::col("path").is_not_null())
            .and_where(Expr::col("path").ne(""))
            .order_by_expr(Expr::col("node_id").eq("local"), Order::Desc)
            .order_by("node_id", Order::Asc)
            .limit(1),
        |r| Ok((r.get::<String>(0)?, r.get::<String>(1)?)),
    )
}

/// Synchronize legacy `projects.device_id` and `projects.path` with the authoritative
/// `project_node_bindings` rows inside the same write transaction so single-truth readers never
/// drift or hit `Code::Forbidden` after local bindings change.
fn sync_project_checkout_columns_tx(
    w: &mut W<'_>,
    ws: &str,
    project_id: &str,
    ts: i64,
) -> Result<()> {
    let preferred = preferred_active_directory_binding(w, ws, project_id)?;
    let (device_id, path) = match preferred {
        Some((nid, p)) if nid == "local" => ("hub".to_owned(), p),
        Some((nid, p)) => (nid, p),
        None => (String::new(), String::new()),
    };
    w.exec(
        Query::update()
            .table("projects")
            .values([
                ("device_id", device_id.into()),
                ("path", path.into()),
                ("updated", ts.into()),
            ])
            .and_where(Expr::col("id").eq(project_id))
            .and_where(Expr::col("workspace_id").eq(ws)),
    )?;
    Ok(())
}

/// Create or update one `(project_id, node_id)` binding and emit `ConfigEvent::Project`.
pub fn upsert_binding(
    w: &mut W<'_>,
    input: &UpsertProjectNodeBinding<'_>,
) -> Result<ProjectNodeBinding> {
    let ts = now();
    w.exec(
        Query::insert()
            .into_table("project_node_bindings")
            .columns(BINDING_COLUMNS)
            .values_panic([
                input.project_id.into(),
                input.workspace_id.into(),
                input.node_id.into(),
                input.status.as_str().into(),
                input.mode.as_str().into(),
                input.path.into(),
                input.access_status.as_str().into(),
                input.access_reason.map(|r| r.as_str()).into(),
                input.access_detail.into(),
                input.verified_at.into(),
                input.next_check_at.into(),
                input.proposed_by.into(),
                input.proposed_reason.into(),
                input.decision_id.into(),
                ts.into(),
                ts.into(),
            ])
            .on_conflict(
                OnConflict::columns(["project_id", "node_id"])
                    .update_columns([
                        "status",
                        "mode",
                        "path",
                        "access_status",
                        "access_reason",
                        "access_detail",
                        "verified_at",
                        "next_check_at",
                        "proposed_by",
                        "proposed_reason",
                        "decision_id",
                        "updated",
                    ])
                    .to_owned(),
            ),
    )?;
    sync_project_checkout_columns_tx(w, input.workspace_id, input.project_id, ts)?;
    w.emit(ConfigEvent::Project {
        ws: input.workspace_id.into(),
        id: input.project_id.into(),
    });
    binding(w, input.workspace_id, input.project_id, input.node_id)?
        .ok_or_else(|| StoreError::Storage("project_node_binding missing after upsert".into()))
}

/// Returns the project ID of any project in `ws` (other than `exclude_project_id`) that already
/// owns the local host directory `canonical_path` (either via `projects.path` on `"hub"`/`"local"`
/// or via a `"local"` directory binding). Matches `POST /api/projects`'s workspace-wide duplicate
/// path check.
pub fn local_path_owner(
    c: &mut impl Read,
    ws: &str,
    canonical_path: &str,
    exclude_project_id: Option<&str>,
) -> Result<Option<String>> {
    node_path_owner(c, ws, "local", canonical_path, exclude_project_id)
}

/// Atomically remove all bindings on `(ws, project_id)` whose `node_id` is not in `visible_nodes`
/// (never pruning `"local"`) and supersede any open alert/proposal decisions for those bindings.
/// Returns the removed `node_id`s in sorted order.
pub fn prune_unavailable_bindings(
    w: &mut W<'_>,
    ws: &str,
    project_id: &str,
    visible_nodes: &std::collections::HashSet<String>,
    actor: Option<&str>,
) -> Result<Vec<String>> {
    let stale: Vec<(String, Option<String>)> = bindings(w, ws, project_id)?
        .into_iter()
        .filter(|b| b.node_id.as_str() != "local" && !visible_nodes.contains(b.node_id.as_str()))
        .map(|b| {
            (
                b.node_id.as_str().to_owned(),
                b.decision_id.map(|d| d.as_str().to_owned()),
            )
        })
        .collect();
    if stale.is_empty() {
        return Ok(Vec::new());
    }
    w.exec(
        Query::delete()
            .from_table("project_node_bindings")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("project_id").eq(project_id))
            .and_where(Expr::col("node_id").is_in(stale.iter().map(|(nid, _)| nid.as_str()))),
    )?;
    for (nid, did) in &stale {
        let _ = supersede_binding_decisions(
            w,
            ws,
            project_id,
            nid,
            did.as_deref(),
            "node_pruned",
            actor,
        )?;
    }
    sync_project_checkout_columns_tx(w, ws, project_id, now())?;
    w.emit(ConfigEvent::Project {
        ws: ws.into(),
        id: project_id.into(),
    });
    Ok(stale.into_iter().map(|(nid, _)| nid).collect())
}

/// Remove one `(project_id, node_id)` binding in `ws`. Returns `true` when a row was removed.
pub fn remove_binding(w: &mut W<'_>, ws: &str, project_id: &str, node_id: &str) -> Result<bool> {
    let deleted = w.exec(
        Query::delete()
            .from_table("project_node_bindings")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("project_id").eq(project_id))
            .and_where(Expr::col("node_id").eq(node_id)),
    )?;
    if deleted > 0 {
        sync_project_checkout_columns_tx(w, ws, project_id, now())?;
        w.emit(ConfigEvent::Project {
            ws: ws.into(),
            id: project_id.into(),
        });
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Binding + project metadata due for periodic background repository access verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueProjectBindingCheck {
    pub binding: ProjectNodeBinding,
    pub project_name: String,
    pub project_kind: String,
    pub remote_url: Option<String>,
    pub default_branch: Option<String>,
}

/// Access verification facts persisted after one Node `check_repo_access` probe.
#[derive(Debug, Clone)]
pub struct UpdateProjectNodeBindingAccess<'a> {
    pub workspace_id: &'a str,
    pub project_id: &'a str,
    pub node_id: &'a str,
    pub status: ProjectNodeBindingStatus,
    pub path: Option<&'a str>,
    pub access_status: ProjectNodeAccessStatus,
    pub access_reason: Option<ProjectNodeAccessReason>,
    pub access_detail: Option<&'a str>,
    pub verified_at: Option<i64>,
    pub next_check_at: Option<i64>,
    pub decision_id: Option<&'a str>,
}

/// Earliest `next_check_at` timestamp (ms) among non-archived `active` bindings and scheduled
/// `invalid` bindings (`next_check_at IS NOT NULL`).
/// Returns `Some(0)` when any `active` binding has never been scheduled (`next_check_at IS NULL`).
/// An `invalid` binding with `next_check_at IS NULL` requires explicit owner/admin re-verification
/// and is excluded from automatic background checks.
pub fn next_due_check_at(c: &mut impl Read) -> Result<Option<i64>> {
    let mut active_or_invalid = Query::select();
    active_or_invalid
        .expr(Expr::cust("MIN(COALESCE(b.next_check_at, 0))"))
        .from_as("project_node_bindings", "b")
        .join_as(
            JoinType::InnerJoin,
            "projects",
            "p",
            Expr::col(("p", "id"))
                .eq(Expr::col(("b", "project_id")))
                .and(Expr::col(("p", "workspace_id")).eq(Expr::col(("b", "workspace_id")))),
        )
        .and_where(Expr::col(("p", "archived")).eq(0_i64))
        .and_where(
            Expr::col(("b", "status"))
                .eq(ProjectNodeBindingStatus::Active.as_str())
                .or(Expr::col(("b", "status"))
                    .eq(ProjectNodeBindingStatus::Invalid.as_str())
                    .and(Expr::col(("b", "next_check_at")).is_not_null())),
        );
    c.one(&active_or_invalid, |r| r.get::<Option<i64>>(0))
        .map(Option::flatten)
}

/// Up to `limit` non-archived bindings due for background access verification:
/// - `active` bindings whose `next_check_at` is `NULL` (never scheduled) or `<= now_ms`
/// - `invalid` bindings whose `next_check_at` is explicitly scheduled (`IS NOT NULL` and `<= now_ms`)
/// Ordered oldest-due first. `invalid` bindings with `next_check_at IS NULL` require explicit
/// owner/admin `POST /verify` or `PUT /nodes/{node_id}` re-confirmation.
pub fn due_bindings_for_check(
    c: &mut impl Read,
    now_ms: i64,
    limit: u64,
) -> Result<Vec<DueProjectBindingCheck>> {
    let mut select = Query::select();
    for col in BINDING_COLUMNS {
        select.column(("b", col));
    }
    select
        .columns([
            ("p", "name"),
            ("p", "kind"),
            ("p", "remote_url"),
            ("p", "default_branch"),
        ])
        .from_as("project_node_bindings", "b")
        .join_as(
            JoinType::InnerJoin,
            "projects",
            "p",
            Expr::col(("p", "id"))
                .eq(Expr::col(("b", "project_id")))
                .and(Expr::col(("p", "workspace_id")).eq(Expr::col(("b", "workspace_id")))),
        )
        .and_where(Expr::col(("p", "archived")).eq(0_i64))
        .and_where(Expr::col(("b", "status")).is_in([
            ProjectNodeBindingStatus::Active.as_str(),
            ProjectNodeBindingStatus::Invalid.as_str(),
        ]))
        .and_where(
            Expr::col(("b", "next_check_at"))
                .lte(now_ms)
                .or(Expr::col(("b", "status"))
                    .eq(ProjectNodeBindingStatus::Active.as_str())
                    .and(Expr::col(("b", "next_check_at")).is_null())),
        )
        .order_by_expr(Expr::cust("COALESCE(b.next_check_at, 0)"), Order::Asc)
        .order_by(("b", "project_id"), Order::Asc)
        .order_by(("b", "node_id"), Order::Asc)
        .limit(limit);
    c.all(&select, |r| {
        Ok(DueProjectBindingCheck {
            binding: binding_from_row(r)?,
            project_name: r.get(16)?,
            project_kind: r.get(17)?,
            remote_url: r.get(18)?,
            default_branch: r.get(19)?,
        })
    })
}

/// Look up one binding in `ws` linked to `decision_id`.
pub fn binding_by_decision(
    c: &mut impl Read,
    ws: &str,
    decision_id: &str,
) -> Result<Option<ProjectNodeBinding>> {
    c.one(
        Query::select()
            .columns(BINDING_COLUMNS)
            .from("project_node_bindings")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("decision_id").eq(decision_id)),
        binding_from_row,
    )
}

/// Update deterministic access verification facts on an existing binding and emit
/// `ConfigEvent::Project`. Keeps `projects.device_id` / `projects.path` synchronized via
/// `sync_project_checkout_columns_tx` inside the same transaction whenever binding `status` or
/// `path` changes. Returns `None` if the binding row was removed concurrently.
pub fn update_binding_access(
    w: &mut W<'_>,
    input: &UpdateProjectNodeBindingAccess<'_>,
) -> Result<Option<ProjectNodeBinding>> {
    let Some(prev) = binding(w, input.workspace_id, input.project_id, input.node_id)? else {
        return Ok(None);
    };
    let ts = now();
    let mut update = Query::update();
    update
        .table("project_node_bindings")
        .value("status", input.status.as_str())
        .value("access_status", input.access_status.as_str())
        .value("access_reason", input.access_reason.map(|r| r.as_str()))
        .value("access_detail", input.access_detail)
        .value("verified_at", input.verified_at)
        .value("next_check_at", input.next_check_at)
        .value("decision_id", input.decision_id)
        .value("updated", ts)
        .and_where(Expr::col("workspace_id").eq(input.workspace_id))
        .and_where(Expr::col("project_id").eq(input.project_id))
        .and_where(Expr::col("node_id").eq(input.node_id));
    if let Some(path) = input.path {
        update.value("path", path);
    }
    let changed = w.exec(&update)?;
    if changed == 0 {
        return Ok(None);
    }
    let path_changed = input
        .path
        .is_some_and(|next| prev.path.as_deref() != Some(next));
    if prev.status != input.status || path_changed {
        sync_project_checkout_columns_tx(w, input.workspace_id, input.project_id, ts)?;
    }
    w.emit(ConfigEvent::Project {
        ws: input.workspace_id.into(),
        id: input.project_id.into(),
    });
    binding(w, input.workspace_id, input.project_id, input.node_id)
}

/// Format the composite `subject_id` for a `(project_id, node_id)` binding decision card.
pub fn binding_subject_id(project_id: &str, node_id: &str) -> String {
    format!("{project_id}:{node_id}")
}

/// Count of open alert and proposal decision cards auto-closed in one transaction.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ClosedBindingDecisions {
    pub alerts: usize,
    pub proposals: usize,
}

/// Supersede any open decision cards matching `(ws, subject_type, subject_id)` (including an
/// optional explicitly linked `current_decision_id`) inside the caller's write transaction.
pub fn supersede_open_decisions_for_subject(
    w: &mut W<'_>,
    ws: &str,
    subject_type: &str,
    subject_id: &str,
    current_decision_id: Option<&str>,
    reason: &str,
    actor: Option<&str>,
) -> Result<usize> {
    let mut closed = 0usize;
    if let Some(did) = current_decision_id
        && let Some(d) = DecisionRows(w).get(did)?
        && d.workspace_id == ws
        && d.status == steve_types::DecisionStatus::Open
        && d.subject_type == subject_type
        && DecisionRows(w).apply_by(
            &d,
            DecisionChange::Supersede,
            &json!({ "auto_closed": true, "reason": reason }),
            None,
            actor,
        )?
    {
        closed += 1;
    }
    while let Some(d) = DecisionRows(w).open_for(ws, subject_type, subject_id)? {
        if !DecisionRows(w).apply_by(
            &d,
            DecisionChange::Supersede,
            &json!({ "auto_closed": true, "reason": reason }),
            None,
            actor,
        )? {
            break;
        }
        closed += 1;
    }
    if closed > 0 && subject_type == PROJECT_NODE_ACCESS_ALERT_SUBJECT {
        metrics::counter!(
            "steve_project_binding_alerts_total",
            "action" => "auto_closed"
        )
        .increment(closed as u64);
    }
    Ok(closed)
}

/// Supersede open access-alert and binding-proposal cards for `(project_id, node_id)` inside `w`.
pub fn supersede_binding_decisions(
    w: &mut W<'_>,
    ws: &str,
    project_id: &str,
    node_id: &str,
    current_decision_id: Option<&str>,
    reason: &str,
    actor: Option<&str>,
) -> Result<ClosedBindingDecisions> {
    let subject_id = binding_subject_id(project_id, node_id);
    let alerts = supersede_open_decisions_for_subject(
        w,
        ws,
        PROJECT_NODE_ACCESS_ALERT_SUBJECT,
        &subject_id,
        current_decision_id,
        reason,
        actor,
    )?;
    let proposals = supersede_open_decisions_for_subject(
        w,
        ws,
        PROJECT_NODE_BINDING_PROPOSAL_SUBJECT,
        &subject_id,
        current_decision_id,
        reason,
        actor,
    )?;
    Ok(ClosedBindingDecisions { alerts, proposals })
}

/// Auto-close all open binding alert and proposal cards for a project when it is archived.
pub fn close_archived_project_decisions(
    w: &mut W<'_>,
    ws: &str,
    project_id: &str,
    actor: Option<&str>,
) -> Result<ClosedBindingDecisions> {
    let mut totals = ClosedBindingDecisions::default();
    for b in bindings(w, ws, project_id)? {
        let closed = supersede_binding_decisions(
            w,
            ws,
            project_id,
            b.node_id.as_str(),
            b.decision_id.as_ref().map(|d| d.as_str()),
            "project_archived",
            actor,
        )?;
        totals.alerts += closed.alerts;
        totals.proposals += closed.proposals;
    }
    Ok(totals)
}

/// Atomically invalidate existing `remote_git` bindings (and drop open `proposed` ones) when a
/// project's `remote_url` or `default_branch` changes so subsequent dispatch fails closed until an
/// authorized owner or Hub administrator explicitly re-verifies or re-binds the target.
/// Leaves `next_check_at = None` so background `run_due_checks` never silently probes or
/// reactivates a changed target.
pub fn invalidate_remote_git_bindings_on_target_change(
    w: &mut W<'_>,
    ws: &str,
    project_id: &str,
    next_remote_url: Option<&str>,
    actor: Option<&str>,
) -> Result<()> {
    let remote_git_bindings: Vec<ProjectNodeBinding> = bindings(w, ws, project_id)?
        .into_iter()
        .filter(|b| b.mode == ProjectNodeBindingMode::RemoteGit)
        .collect();
    for b in remote_git_bindings {
        let node_id = b.node_id.as_str();
        let dec_id = b.decision_id.as_ref().map(|d| d.as_str());
        if b.status == ProjectNodeBindingStatus::Proposed {
            let _ = remove_binding(w, ws, project_id, node_id)?;
        } else {
            let (access_status, access_reason, access_detail) = if next_remote_url.is_none() {
                (
                    ProjectNodeAccessStatus::Denied,
                    Some(ProjectNodeAccessReason::RemoteMissing),
                    Some("project remote repository URL cleared"),
                )
            } else {
                (
                    ProjectNodeAccessStatus::Unknown,
                    Some(ProjectNodeAccessReason::InvalidTarget),
                    Some("project remote repository target changed; re-verify binding"),
                )
            };
            let _ = update_binding_access(
                w,
                &UpdateProjectNodeBindingAccess {
                    workspace_id: ws,
                    project_id,
                    node_id,
                    status: ProjectNodeBindingStatus::Invalid,
                    path: None,
                    access_status,
                    access_reason,
                    access_detail,
                    verified_at: None,
                    next_check_at: None,
                    decision_id: None,
                },
            )?;
        }
        let _ = supersede_binding_decisions(
            w,
            ws,
            project_id,
            node_id,
            dec_id,
            "remote_target_changed",
            actor,
        )?;
    }
    Ok(())
}

/// The columns of a project this module reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectBrief {
    pub name: String,
    pub kind: String,
    pub path: String,
    pub archived: bool,
    pub device_id: String,
    pub remote_url: Option<String>,
    pub default_branch: Option<String>,
}

/// A project in a workspace.
pub fn project(c: &mut impl Read, ws: &str, id: &str) -> Result<Option<ProjectBrief>> {
    c.one(
        Query::select()
            .columns([
                "name",
                "kind",
                "path",
                "archived",
                "device_id",
                "remote_url",
                "default_branch",
            ])
            .from("projects")
            .and_where(Expr::col("id").eq(id))
            .and_where(Expr::col("workspace_id").eq(ws)),
        |r| {
            Ok(ProjectBrief {
                name: r.get(0)?,
                kind: r.get(1)?,
                path: r.get(2)?,
                archived: r.get::<i64>(3)? != 0,
                device_id: r.get(4)?,
                remote_url: r.get(5)?,
                default_branch: r.get(6)?,
            })
        },
    )
}

/// `(id, name, path)` of the workspace's unarchived git projects across any device.
pub fn git_projects(c: &mut impl Read, ws: &str) -> Result<Vec<(String, String, String)>> {
    c.all(
        Query::select()
            .columns(["id", "name", "path"])
            .from("projects")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("kind").eq("git"))
            .and_where(Expr::col("archived").eq(0_i64))
            .order_by("name", Order::Asc),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
}

/// The project's release action, if it has one (accepted ≠ finished there).
pub fn project_release(c: &mut impl Read, ws: &str, id: &str) -> Result<Option<String>> {
    Ok(c.one(
        Query::select()
            .columns(["release"])
            .from("projects")
            .and_where(Expr::col("id").eq(id))
            .and_where(Expr::col("workspace_id").eq(ws)),
        |r| r.get::<Option<String>>(0),
    )?
    .flatten()
    .filter(|r| !r.trim().is_empty()))
}

pub fn named_projects(c: &mut impl Read, ws: &str, name: &str) -> Result<Vec<String>> {
    c.all(
        Query::select()
            .columns(["id"])
            .from("projects")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("archived").eq(0_i64))
            .and_where(Expr::col("id").eq(name).or(Expr::col("name").eq(name)))
            .order_by_expr(Expr::col("id").eq(name), Order::Desc)
            .limit(2),
        |r| r.get(0),
    )
}

pub fn active_names(c: &mut impl Read, ws: &str) -> Result<Vec<(String, String)>> {
    c.all(
        Query::select()
            .columns(["id", "name"])
            .from("projects")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("archived").eq(0_i64))
            .order_by("name", Order::Asc),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProjectReviewSettings {
    pub review_skill_id: Option<String>,
    pub pre_merge_checks: Vec<steve_types::PreMergeCheckRule>,
}

/// Review skill override and declarative pre-merge checks configured for `id`.
pub fn review_settings(
    c: &mut impl Read,
    ws: &str,
    id: &str,
) -> Result<Option<ProjectReviewSettings>> {
    c.one(
        Query::select()
            .columns(["review_skill_id", "pre_merge_checks"])
            .from("projects")
            .and_where(Expr::col("id").eq(id))
            .and_where(Expr::col("workspace_id").eq(ws)),
        |r| {
            let review_skill_id: Option<String> = r.get(0)?;
            let raw_checks: String = r.get(1)?;
            let pre_merge_checks = if raw_checks.trim().is_empty() {
                Vec::new()
            } else {
                serde_json::from_str(&raw_checks).map_err(|e| {
                    crate::StoreError::Storage(format!(
                        "corrupt project pre_merge_checks JSON: {e}"
                    ))
                })?
            };
            Ok(ProjectReviewSettings {
                review_skill_id: review_skill_id.filter(|s| !s.trim().is_empty()),
                pre_merge_checks,
            })
        },
    )
}
