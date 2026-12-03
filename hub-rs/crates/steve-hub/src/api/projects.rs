//! `/api/projects*` and `/api/fs/browse`.
//!
//! All host directory browsing, existence checks, git detection, and README reads go through the
//! colocated Node over `steve-node-api`; the Hub never touches project directories on disk.

use std::collections::HashMap;
use std::path::Path as FsPath;
use std::sync::Arc;

use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::response::IntoResponse;
use serde_json::{Value, json};
use steve_node_api as na;
use steve_store::{Members, StoreError};
use steve_types::{
    ProjectNodeAccessStatus, ProjectNodeBindingMode, ProjectNodeBindingStatus,
    ProjectNodeBindingsResponse, ProjectNodeCandidate, PruneProjectNodeBindingsResponse,
    UpsertProjectNodeBindingRequest,
};

/// Maximum accepted length (bytes) for a bound project directory path.
const MAX_PROJECT_PATH_LEN: usize = 4096;

use super::misc::FAST;
use super::{ApiResult, AppState, Ctx, Noun, Patch, check_len, json_body, ok, own, own_bot};
use crate::config::home_dir;
use crate::error::ApiError;
use crate::js;
use crate::wire::store::{NewProject, Obj};
use crate::wire::workspaces::PlacementError;

/// `path.normalize`: folds `.`/`..` and repeated slashes, keeps a trailing slash.
pub fn normalize(p: &str) -> String {
    if p.is_empty() {
        return ".".into();
    }
    let abs = p.starts_with('/');
    let trailing = p.ends_with('/');
    let mut parts: Vec<&str> = vec![];
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|l| *l != "..") {
                    parts.pop();
                } else if !abs {
                    parts.push("..");
                }
            }
            s => parts.push(s),
        }
    }
    let mut out = parts.join("/");
    if abs {
        out.insert(0, '/');
    }
    if out.is_empty() {
        return if abs { "/".into() } else { ".".into() };
    }
    if trailing && !out.ends_with('/') {
        out.push('/');
    }
    out
}

/// `path.join(a, b)`.
pub fn join(a: &str, b: &str) -> String {
    let joined = [a, b]
        .iter()
        .filter(|s| !s.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("/");
    normalize(&joined)
}

/// `~` and `~/x` → `$HOME` and `$HOME/x`; anything else unchanged.
pub fn expand(p: &str) -> String {
    match p.strip_prefix("~/") {
        Some(rest) => join(&home_dir().to_string_lossy(), rest),
        None if p == "~" => home_dir().to_string_lossy().into_owned(),
        None => p.to_string(),
    }
}

/// `设备离线` is a 503: the device may come back, the request was fine.
pub(super) fn offline() -> ApiError {
    ApiError::Json(503, steve_i18n::t!("hub.workspaces.offline"))
}

pub(super) fn placement_error(e: PlacementError) -> ApiError {
    match e {
        PlacementError::Offline { .. } | PlacementError::LocalOff => offline(),
        e @ PlacementError::NotOwners { .. } => ApiError::Json(403, e.to_string()),
        e => ApiError::internal(e.to_string()),
    }
}

fn local_node(st: &AppState) -> Result<Arc<dyn na::Node>, ApiError> {
    st.workspaces
        .as_ref()
        .and_then(|ws| ws.local_node())
        .ok_or_else(offline)
}

fn map_node_err(e: na::Error) -> ApiError {
    if e.reason
        .as_ref()
        .is_some_and(|r| r.is(na::NodeReason::LocalNodeUpdating))
    {
        return ApiError::Json(503, steve_i18n::t!("hub.node.local_updating"));
    }
    match e.code {
        na::Code::Unavailable => offline(),
        na::Code::Forbidden => ApiError::Json(403, e.safe_detail),
        na::Code::Invalid => ApiError::bad_request(e.safe_detail),
        _ => ApiError::internal(e.safe_detail),
    }
}

#[derive(serde::Deserialize)]
pub(super) struct Registration {
    name: String,
    #[serde(default)]
    description: String,
    worktree: Option<bool>,
    default_bot: Option<String>,
}

impl Registration {
    pub(super) fn check(&self, bad: &mut Vec<String>) {
        if !check_len(&self.name, 1, 40) {
            bad.push("name".into());
        }
        if !check_len(&self.description, 0, 1000) {
            bad.push("description".into());
        }
    }

    pub(super) async fn validate(&self, st: &AppState, c: &Ctx) -> Result<(), ApiError> {
        if let Some(bot) = self.default_bot.clone().filter(|b| !b.is_empty()) {
            let ws = c.ws.clone();
            st.read(move |r| Ok(own_bot(r, &bot, &ws)?)).await?;
        }
        Ok(())
    }

    pub(super) async fn save(
        self,
        st: &AppState,
        c: Ctx,
        path: String,
        git: bool,
    ) -> Result<Value, ApiError> {
        let Self {
            name,
            description,
            worktree,
            default_bot,
        } = self;
        st.write(move |r| {
            if r.project_by_path(&c.ws, &path)?.is_some() {
                return Err(already_project());
            }
            let x = r.project_create(
                &c.ws,
                &NewProject {
                    name,
                    description,
                    device_id: "hub".into(),
                    path: path.clone(),
                    kind: if git { "git" } else { "dir" }.into(),
                    worktree: git && worktree.unwrap_or(true),
                    default_bot,
                    release: None,
                },
            )?;
            let id = x.get("id").and_then(Value::as_str).unwrap_or_default();
            r.audit(&c.me, "project.create", id, &json!({ "path": path }), &c.ws)?;
            Ok(Value::Object(x))
        })
        .await
    }
}

pub(super) fn already_project() -> ApiError {
    ApiError::bad_request(steve_i18n::t!("hub.project.already_project"))
}

#[derive(serde::Deserialize)]
struct CreateBody {
    #[serde(flatten)]
    registration: Registration,
    path: String,
    node: Option<String>,
}

#[derive(serde::Deserialize)]
struct PatchBody {
    name: Option<String>,
    description: Option<String>,
    worktree: Option<bool>,
    #[serde(default)]
    default_bot: Patch<String>,
    archived: Option<bool>,
    #[serde(default)]
    release: Patch<Value>,
}

#[derive(serde::Deserialize)]
struct ReleaseIn {
    kind: String,
    cmd: String,
}

#[derive(serde::Deserialize)]
struct DescribeBody {
    path: String,
}

pub async fn create(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    require_fs_owner(&c)?;
    let req: CreateBody = json_body(&b)?;
    let mut bad = Vec::new();
    req.registration.check(&mut bad);
    if req.path.is_empty() {
        bad.push("path".into());
    }
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }
    let CreateBody {
        registration,
        path: raw,
        node,
    } = req;
    on_builtin_node(node.as_deref())?;
    registration.validate(&st, &c).await?;
    let local = local_node(&st)?;
    let info = local
        .describe_dir(na::DescribeDirRequest {
            path: raw.clone(),
            with_readme: false,
        })
        .await
        .map_err(map_node_err)?;
    if !info.exists || !info.is_dir {
        return Err(ApiError::bad_request(steve_i18n::t!(
            "hub.project.dir_missing",
            path = raw
        )));
    }
    let raw_path = if info.resolved_path.is_empty() {
        expand(&raw)
    } else {
        info.resolved_path
    };
    let path = raw_path.trim_end_matches('/').to_owned();
    if path.is_empty() || crate::wire::node_binding::root_id(FsPath::new(&path)).is_none() {
        return Err(ApiError::bad_request(steve_i18n::t!(
            "hub.project.binding_invalid_path"
        )));
    }
    ok(registration.save(&st, c, path, info.git).await?)
}

/// Rejects ASCII control characters (`\0`, `\r`, `\n`) in release script commands so approval card
/// displays and shell invocations cannot be spoofed or split across lines.
fn valid_release_cmd(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    check_len(trimmed, 1, 2000) && !trimmed.chars().any(char::is_control)
}

fn record_release_config_metric(action: &'static str, outcome: &'static str) {
    metrics::counter!(
        "steve_release_config_mutations_total",
        "action" => action,
        "outcome" => outcome,
    )
    .increment(1);
}

pub async fn patch_one(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    let (i, ws) = (id.clone(), c.ws.clone());
    st.read(move |r| Ok(own(r.project_get(&i)?, &ws, Noun::Project)?))
        .await?;
    let req: PatchBody = json_body(&b)?;
    let release_action: Option<&'static str> = match &req.release {
        Patch::Missing => None,
        Patch::Value(None) => Some("clear"),
        Patch::Value(Some(_)) => Some("update"),
    };
    if let Some(action) = release_action
        && (steve_store::base::Viewer::bare(&c.ws, &c.me).is_service()
            || c.user.get("role").and_then(Value::as_str) != Some("owner"))
    {
        record_release_config_metric(action, "forbidden");
        return Err(ApiError::Json(
            403,
            steve_i18n::t!("hub.project.release_owner_only"),
        ));
    }
    let mut bad = Vec::new();
    let mut p = Obj::new();
    if let Some(x) = req.name {
        if !check_len(&x, 1, 40) {
            bad.push("name".into());
        } else {
            p.insert("name".into(), json!(x));
        }
    }
    if let Some(x) = req.description {
        if !check_len(&x, 0, 1000) {
            bad.push("description".into());
        } else {
            let x = steve_store::seeded::stored(&x, steve_store::seeded::PROJECT[0].1).unwrap_or(x);
            p.insert("description".into(), json!(x));
        }
    }
    if let Some(x) = req.worktree {
        p.insert("worktree".into(), json!(x));
    }
    if let Some(x) = req.default_bot.into_option() {
        p.insert("default_bot".into(), json!(x));
    }
    if let Some(x) = req.archived {
        p.insert("archived".into(), json!(x));
    }
    let mut release_audit: Option<(&'static str, Value)> = None;
    match req.release {
        Patch::Missing => {}
        Patch::Value(None) => {
            p.insert("release".into(), Value::Null);
            release_audit = Some(("project.release.clear", json!({ "release": Value::Null })));
        }
        Patch::Value(Some(v)) => match serde_json::from_value::<ReleaseIn>(v) {
            Ok(r) if r.kind == "script" && valid_release_cmd(&r.cmd) => {
                let cmd = r.cmd.trim().to_string();
                p.insert(
                    "release".into(),
                    json!(steve_store::Release {
                        kind: r.kind,
                        cmd: cmd.clone(),
                    }),
                );
                release_audit = Some((
                    "project.release.update",
                    json!({ "kind": "script", "cmd": cmd }),
                ));
            }
            _ => bad.push("release".into()),
        },
    }
    if !bad.is_empty() {
        if let Some(action) = release_action {
            record_release_config_metric(action, "invalid");
        }
        return Err(ApiError::Invalid(bad));
    }
    st.write(move |r| {
        if let Some(action) = release_action {
            let is_release_owner = r
                .0
                .read::<_, StoreError>(|tx| steve_store::approval::release_owner(tx, &c.ws, &c.me))
                .map_err(|e| ApiError::internal(e.to_string()))?;
            if !is_release_owner {
                record_release_config_metric(action, "forbidden");
                return Err(ApiError::Json(
                    403,
                    steve_i18n::t!("hub.project.release_owner_only"),
                ));
            }
        }
        if let Some(Value::String(bot)) = p.get("default_bot")
            && !bot.is_empty()
        {
            own_bot(r, bot, &c.ws)?;
        }
        let updated = r.project_patch(&id, &p, &c.me)?;
        if let Some((audit_action, detail)) = release_audit {
            r.audit(&c.me, audit_action, &id, &detail, &c.ws)?;
        }
        if let Some(action) = release_action {
            record_release_config_metric(action, "ok");
        }
        ok(Value::Object(updated))
    })
    .await
}

/// Let Steve draft a description from what is in the directory (read on the colocated Node).
pub async fn describe(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    require_fs_owner(&c)?;
    let req: DescribeBody = json_body(&b)?;
    if req.path.is_empty() {
        return Err(ApiError::Invalid(vec!["path".into()]));
    }
    let raw = req.path;
    let missing = || ApiError::bad_request(steve_i18n::t!("hub.project.dir_missing", path = raw));
    let local = local_node(&st)?;
    let info = local
        .describe_dir(na::DescribeDirRequest {
            path: raw.clone(),
            with_readme: true,
        })
        .await
        .map_err(map_node_err)?;
    if !info.exists || !info.is_dir {
        return Err(missing());
    }
    let path = if info.resolved_path.is_empty() {
        expand(&raw)
    } else {
        info.resolved_path
    };
    let list = info.files.join(", ");
    let readme = info
        .readmes
        .into_iter()
        .map(|(name, text)| format!("{name}:\n{text}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    let prompt = format!(
        "Describe this project directory for an assistant that routes tasks to projects. Chinese, one or two sentences: what it is and what kind of work happens there. ONLY JSON {{\"name\":\"<= 12 chars\",\"description\":\"\"}}\nPath: {path}\nFiles: {list}\n\n{readme}"
    );
    let reply = st
        .domain
        .claude_print("title", &c.ws, &prompt, FAST, 60_000)
        .await?;
    let r = js::first_json(&reply)?.unwrap_or_else(|| json!({}));
    let get = |k: &str| r.get(k).filter(|x| !x.is_null()).map(js::string);
    let base = FsPath::new(&path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    ok(
        json!({ "name": get("name").unwrap_or(base), "description": get("description").unwrap_or_default(), "git": info.git }),
    )
}

/// The Node a project is being made on: only the Hub's built-in one runs sessions so far.
pub(super) fn on_builtin_node(node: Option<&str>) -> Result<(), ApiError> {
    match node {
        None | Some("" | "hub") => Ok(()),
        Some(_) => Err(ApiError::bad_request(steve_i18n::t!(
            "hub.project.node_remote_unsupported"
        ))),
    }
}

/// The directory chooser of a new project: delegated to the colocated Node (`browse_dir` RPC),
/// for the instance owner only.
pub async fn browse(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    require_fs_owner(&c)?;
    on_builtin_node(q.get("node").map(String::as_str))?;
    let raw = q.get("path").cloned().unwrap_or_default();
    let local = local_node(&st)?;
    let resp = local
        .browse_dir(na::BrowseDirRequest { path: raw })
        .await
        .map_err(map_node_err)?;
    ok(json!(resp))
}

pub(super) fn require_fs_owner(c: &Ctx) -> Result<(), ApiError> {
    if c.user.get("role").and_then(Value::as_str) == Some("owner") {
        Ok(())
    } else {
        Err(ApiError::Json(
            403,
            steve_i18n::t!("hub.project.browse_owner_only"),
        ))
    }
}

#[derive(Debug, thiserror::Error)]
enum BindingWriteError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Api(#[from] ApiError),
}

impl From<BindingWriteError> for ApiError {
    fn from(e: BindingWriteError) -> Self {
        match e {
            BindingWriteError::Api(err) => err,
            BindingWriteError::Store(err) => {
                tracing::error!("project node binding store error: {err}");
                ApiError::internal(steve_i18n::t!("hub.error.generic"))
            }
        }
    }
}

fn record_binding_metric(op: &'static str, ok: bool) {
    metrics::counter!(
        "steve_project_node_binding_total",
        "op" => op,
        "outcome" => if ok { "ok" } else { "error" }
    )
    .increment(1);
}

fn normalize_binding_path(raw: &str, is_local: bool) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_PROJECT_PATH_LEN
        || trimmed.chars().any(char::is_control)
        || trimmed.split('/').any(|seg| seg == "..")
    {
        return None;
    }
    if is_local {
        if !trimmed.starts_with('/') {
            return None;
        }
        let cleaned = normalize(trimmed).trim_end_matches('/').to_owned();
        if cleaned.is_empty() || crate::wire::node_binding::root_id(FsPath::new(&cleaned)).is_none()
        {
            return None;
        }
        return Some(cleaned);
    }
    if trimmed.starts_with('/') {
        let cleaned = normalize(trimmed).trim_end_matches('/').to_owned();
        return (!cleaned.is_empty()).then_some(cleaned);
    }
    let cleaned = trimmed.trim_end_matches('/');
    if cleaned.is_empty() {
        return None;
    }
    let (root, rel) = cleaned.split_once('/').unwrap_or((cleaned, ""));
    na::RootId::new(root).ok()?;
    na::RelPath::new(rel).ok()?;
    Some(cleaned.to_owned())
}

/// `GET /api/projects/{id}/nodes`: list Project <-> Node bindings and workspace candidate Nodes.
pub async fn list_nodes(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    let store = st.backend.0.clone();
    let (ws, me, pid) = (c.ws.clone(), c.me.clone(), id.clone());
    let (all_bindings, editable) = super::blocking(move || -> Result<_, ApiError> {
        store
            .read::<_, StoreError>(|r| {
                let exists = steve_store::projects::project(r, &ws, &pid)?.is_some();
                if !exists {
                    return Ok(None);
                }
                let bindings = steve_store::projects::bindings(r, &ws, &pid)?;
                let editable = Members::new(r).role(&ws, &me)?.as_deref() == Some("owner");
                Ok(Some((bindings, editable)))
            })
            .map_err(|e| {
                tracing::error!("project node binding list error: {e}");
                ApiError::internal(steve_i18n::t!("hub.error.generic"))
            })?
            .ok_or_else(|| ApiError::not_found(Noun::Project.missing()))
    })
    .await?;

    let dispatch_nodes = st.domain.dispatch_nodes(&c.ws).await?;
    let visible_ids: std::collections::HashSet<&str> =
        dispatch_nodes.nodes.iter().map(|n| n.id.as_str()).collect();
    let mut visible_bindings = Vec::new();
    let mut stale_bindings = Vec::new();
    for b in all_bindings {
        if visible_ids.contains(b.node_id.as_str()) {
            visible_bindings.push(b);
        } else {
            stale_bindings.push(b);
        }
    }
    let unavailable_bindings = stale_bindings.len();
    let by_node: HashMap<&str, &steve_types::ProjectNodeBinding> = visible_bindings
        .iter()
        .map(|b| (b.node_id.as_str(), b))
        .collect();
    let candidates = dispatch_nodes
        .nodes
        .into_iter()
        .map(|n| {
            let binding = by_node.get(n.id.as_str()).copied().cloned();
            ProjectNodeCandidate {
                bound: binding.is_some(),
                binding,
                name: (!n.name.is_empty()).then_some(n.name),
                id: n.id.into(),
                local: n.local,
                online: n.online,
            }
        })
        .collect();

    Ok(Json(ProjectNodeBindingsResponse {
        project_id: id.into(),
        editable,
        bindings: visible_bindings,
        unavailable_bindings,
        stale_bindings: if editable { stale_bindings } else { Vec::new() },
        candidates,
    })
    .into_response())
}

/// Refresh the Hub's local workspace roots on the blocking pool without blocking async workers.
async fn refresh_local_roots(st: &AppState, project_id: &str) {
    let Some(ws) = st.workspaces.clone() else {
        return;
    };
    match super::blocking(move || Ok(ws.refresh_roots())).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            tracing::warn!(project_id, "failed to refresh local workspace roots: {e}");
        }
        Err(e) => {
            tracing::warn!(
                project_id,
                "local workspace root refresh task failed: {e:?}"
            );
        }
    }
}

/// `POST /api/projects/{id}/nodes/prune`: remove stale/unavailable remote Node bindings (owner-only).
pub async fn prune_nodes(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    let result = prune_nodes_inner(&st, c, id).await;
    record_binding_metric("prune", result.is_ok());
    result
}

async fn prune_nodes_inner(st: &AppState, c: Ctx, id: String) -> ApiResult {
    let dispatch_nodes = st.domain.dispatch_nodes(&c.ws).await?;
    let mut visible_ids: std::collections::HashSet<String> =
        dispatch_nodes.nodes.into_iter().map(|n| n.id).collect();
    visible_ids.insert("local".to_owned());

    let store = st.backend.0.clone();
    let project_id = id.clone();
    let removed = super::blocking(move || -> Result<Vec<String>, ApiError> {
        let out: Result<Vec<String>, BindingWriteError> = store.write(|tx| {
            if Members::new(tx).role(&c.ws, &c.me)?.as_deref() != Some("owner") {
                return Err(
                    ApiError::Json(403, steve_i18n::t!("hub.project.binding_owner_only")).into(),
                );
            }
            let Some(proj) = steve_store::projects::project(tx, &c.ws, &id)? else {
                return Err(ApiError::not_found(Noun::Project.missing()).into());
            };
            if proj.archived {
                return Err(
                    ApiError::Json(409, steve_i18n::t!("hub.project.binding_archived")).into(),
                );
            }
            let removed =
                steve_store::projects::prune_unavailable_bindings(tx, &c.ws, &id, &visible_ids)?;
            if !removed.is_empty() {
                tx.audit(
                    &c.ws,
                    &c.me,
                    "project.node.prune",
                    &id,
                    &json!({ "removed_nodes": removed }),
                )?;
            }
            Ok(removed)
        });
        out.map_err(Into::into)
    })
    .await?;

    Ok(Json(PruneProjectNodeBindingsResponse {
        project_id: project_id.into(),
        removed: removed.into_iter().map(Into::into).collect(),
    })
    .into_response())
}

/// `PUT /api/projects/{id}/nodes/{node_id}`: bind or update one Node on a project (owner-only).
pub async fn upsert_node(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path((id, node_id)): Path<(String, String)>,
    b: Bytes,
) -> ApiResult {
    let result = upsert_node_inner(&st, c, id, node_id, b).await;
    record_binding_metric("bind", result.is_ok());
    result
}

async fn upsert_node_inner(
    st: &AppState,
    c: Ctx,
    id: String,
    node_id: String,
    b: Bytes,
) -> ApiResult {
    if na::NodeId::new(node_id.clone()).is_err() {
        return Err(ApiError::Invalid(vec!["node_id".into()]));
    }
    let is_local = node_id == "local";
    if is_local {
        require_fs_owner(&c)?;
    }
    let req: UpsertProjectNodeBindingRequest = json_body(&b)?;
    let validated_path: Option<String> = match req.mode {
        ProjectNodeBindingMode::Directory => {
            let raw = req.path.as_deref().unwrap_or("");
            let Some(cleaned) = normalize_binding_path(raw, is_local) else {
                return Err(ApiError::bad_request(steve_i18n::t!(
                    "hub.project.binding_invalid_path"
                )));
            };
            Some(cleaned)
        }
        ProjectNodeBindingMode::RemoteGit => {
            if req.path.as_deref().is_some_and(|p| !p.trim().is_empty()) {
                return Err(ApiError::Invalid(vec!["path".into()]));
            }
            None
        }
    };

    let mode = req.mode;
    // Validate workspace ownership, project state, and anti-enumeration boundaries before probing
    // the host filesystem or checking PR-1 execution support.
    let store_chk = st.backend.0.clone();
    let (ws_chk, me_chk, pid_chk, nid_chk) =
        (c.ws.clone(), c.me.clone(), id.clone(), node_id.clone());
    super::blocking(move || -> Result<(), ApiError> {
        let out: Result<(), BindingWriteError> = store_chk.read(|r| {
            if Members::new(r).role(&ws_chk, &me_chk)?.as_deref() != Some("owner") {
                return Err(
                    ApiError::Json(403, steve_i18n::t!("hub.project.binding_owner_only")).into(),
                );
            }
            let Some(proj) = steve_store::projects::project(r, &ws_chk, &pid_chk)? else {
                return Err(ApiError::not_found(Noun::Project.missing()).into());
            };
            if proj.archived {
                return Err(
                    ApiError::Json(409, steve_i18n::t!("hub.project.binding_archived")).into(),
                );
            }
            if mode == ProjectNodeBindingMode::RemoteGit
                && proj.remote_url.as_deref().is_none_or(str::is_empty)
            {
                return Err(ApiError::Json(
                    409,
                    steve_i18n::t!("hub.project.binding_remote_required"),
                )
                .into());
            }
            if nid_chk != "local" {
                // Check ownership first so non-owners never observe whether another user's Node
                // exists or is paused/revoked (#744-B7).
                if steve_store::node_directory::owner(r, &nid_chk)?.as_deref()
                    != Some(me_chk.as_str())
                {
                    return Err(ApiError::not_found(steve_i18n::t!(
                        "hub.project.binding_node_not_found"
                    ))
                    .into());
                }
                match crate::wire::node_binding::remote_refusal(r, &nid_chk, &ws_chk)? {
                    None => {}
                    Some(crate::wire::node_binding::RemoteRefusal::Shared) => {
                        return Err(
                            ApiError::Json(403, steve_i18n::t!("hub.node.remote.shared")).into(),
                        );
                    }
                    Some(crate::wire::node_binding::RemoteRefusal::Inactive) => {
                        return Err(ApiError::Json(
                            409,
                            steve_i18n::t!("hub.project.binding_node_inactive"),
                        )
                        .into());
                    }
                    Some(crate::wire::node_binding::RemoteRefusal::NotOwner) => {
                        return Err(ApiError::not_found(steve_i18n::t!(
                            "hub.project.binding_node_not_found"
                        ))
                        .into());
                    }
                }
            }
            Ok(())
        });
        out.map_err(Into::into)
    })
    .await?;

    // Remote Node and RemoteGit execution are not enabled yet in PR 1: fail closed instead of
    // storing an active binding that execution unconditionally rejects.
    if !is_local || mode != ProjectNodeBindingMode::Directory {
        return Err(ApiError::Json(
            409,
            steve_i18n::t!("hub.project.binding_exec_unsupported"),
        ));
    }

    // Verify local host directory existence and canonicalize symlinks (blocking symlinks to `/`).
    let raw_local = validated_path
        .ok_or_else(|| ApiError::bad_request(steve_i18n::t!("hub.project.binding_invalid_path")))?;
    let local = local_node(st)?;
    let info = local
        .describe_dir(na::DescribeDirRequest {
            path: raw_local.clone(),
            with_readme: false,
        })
        .await
        .map_err(map_node_err)?;
    if !info.exists || !info.is_dir {
        return Err(ApiError::bad_request(steve_i18n::t!(
            "hub.project.dir_missing",
            path = raw_local
        )));
    }
    let canonical_local = if info.resolved_path.is_empty() {
        raw_local
    } else {
        info.resolved_path
    }
    .trim_end_matches('/')
    .to_owned();
    if canonical_local.is_empty()
        || crate::wire::node_binding::root_id(FsPath::new(&canonical_local)).is_none()
    {
        return Err(ApiError::bad_request(steve_i18n::t!(
            "hub.project.binding_invalid_path"
        )));
    }

    let store = st.backend.0.clone();
    let binding = super::blocking(move || -> Result<_, ApiError> {
        let out: Result<_, BindingWriteError> = store.write(|tx| {
            if Members::new(tx).role(&c.ws, &c.me)?.as_deref() != Some("owner") {
                return Err(
                    ApiError::Json(403, steve_i18n::t!("hub.project.binding_owner_only")).into(),
                );
            }
            let Some(proj) = steve_store::projects::project(tx, &c.ws, &id)? else {
                return Err(ApiError::not_found(Noun::Project.missing()).into());
            };
            if proj.archived {
                return Err(
                    ApiError::Json(409, steve_i18n::t!("hub.project.binding_archived")).into(),
                );
            }
            if is_local
                && steve_store::projects::local_path_owner(tx, &c.ws, &canonical_local, Some(&id))?
                    .is_some()
            {
                return Err(already_project().into());
            }
            let saved = steve_store::projects::upsert_binding(
                tx,
                &steve_store::projects::UpsertProjectNodeBinding {
                    project_id: &id,
                    workspace_id: &c.ws,
                    node_id: &node_id,
                    status: ProjectNodeBindingStatus::Active,
                    mode,
                    path: Some(canonical_local.as_str()),
                    access_status: ProjectNodeAccessStatus::Unknown,
                    access_reason: None,
                    access_detail: None,
                    verified_at: None,
                    next_check_at: None,
                    proposed_by: None,
                    proposed_reason: None,
                    decision_id: None,
                },
            )?;
            tx.audit(
                &c.ws,
                &c.me,
                "project.node.bind",
                &id,
                &json!({
                    "node_id": node_id,
                    "mode": mode.as_str(),
                    "path": canonical_local,
                }),
            )?;
            Ok(saved)
        });
        out.map_err(Into::into)
    })
    .await?;

    if is_local {
        refresh_local_roots(st, binding.project_id.as_str()).await;
    }
    Ok(Json(binding).into_response())
}

/// `DELETE /api/projects/{id}/nodes/{node_id}`: unbind a Node from a project (owner-only).
pub async fn delete_node(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path((id, node_id)): Path<(String, String)>,
) -> ApiResult {
    let result = delete_node_inner(&st, c, id, node_id).await;
    record_binding_metric("unbind", result.is_ok());
    result
}

async fn delete_node_inner(st: &AppState, c: Ctx, id: String, node_id: String) -> ApiResult {
    if na::NodeId::new(node_id.clone()).is_err() {
        return Err(ApiError::Invalid(vec!["node_id".into()]));
    }
    let is_local = node_id == "local";
    if is_local {
        require_fs_owner(&c)?;
    }
    let store = st.backend.0.clone();
    let project_id_for_log = id.clone();
    super::blocking(move || -> Result<(), ApiError> {
        let out: Result<(), BindingWriteError> = store.write(|tx| {
            if Members::new(tx).role(&c.ws, &c.me)?.as_deref() != Some("owner") {
                return Err(
                    ApiError::Json(403, steve_i18n::t!("hub.project.binding_owner_only")).into(),
                );
            }
            let Some(proj) = steve_store::projects::project(tx, &c.ws, &id)? else {
                return Err(ApiError::not_found(Noun::Project.missing()).into());
            };
            if proj.archived {
                return Err(
                    ApiError::Json(409, steve_i18n::t!("hub.project.binding_archived")).into(),
                );
            }
            if !steve_store::projects::remove_binding(tx, &c.ws, &id, &node_id)? {
                return Err(
                    ApiError::not_found(steve_i18n::t!("hub.project.binding_not_found")).into(),
                );
            }
            tx.audit(
                &c.ws,
                &c.me,
                "project.node.unbind",
                &id,
                &json!({ "node_id": node_id }),
            )?;
            Ok(())
        });
        out.map_err(Into::into)
    })
    .await?;
    if is_local {
        refresh_local_roots(st, &project_id_for_log).await;
    }
    ok(json!({ "ok": true }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_paths() {
        assert_eq!(normalize("/a//b/../c/"), "/a/c/");
        assert_eq!(normalize("/a/./b"), "/a/b");
        assert_eq!(normalize("/.."), "/");
        assert_eq!(join("/home/user", ""), "/home/user");
        assert_eq!(join("/home/user", "x/"), "/home/user/x/");
        assert_eq!(join("/home/user/", "x"), "/home/user/x");
        assert_eq!(expand("/abs"), "/abs");
        assert_eq!(expand("~x"), "~x");
    }

    #[test]
    fn an_offline_node_is_a_503_device_offline() {
        assert_eq!(
            map_node_err(na::Error::new(na::Code::Unavailable, "link down")),
            ApiError::Json(503, "设备离线".into())
        );
        assert_eq!(
            placement_error(PlacementError::Offline { device: "n".into() }),
            ApiError::Json(503, "设备离线".into())
        );
        assert_eq!(
            placement_error(PlacementError::LocalOff),
            ApiError::Json(503, "设备离线".into())
        );
    }

    #[test]
    fn a_project_is_made_on_the_built_in_node_only() {
        for node in [None, Some(""), Some("hub")] {
            assert!(on_builtin_node(node).is_ok(), "{node:?}");
        }
        assert!(matches!(
            on_builtin_node(Some("nod_laptop")),
            Err(ApiError::Json(400, _))
        ));
    }
}

/// Routes mounted behind the shared API login and body-limit layers.
pub(crate) fn routes() -> axum::Router<super::AppState> {
    use super::*;
    Router::new()
        .route("/projects", post(projects::create))
        .route("/projects/describe", post(projects::describe))
        .route("/projects/{id}", patch(projects::patch_one))
        .route("/projects/{id}/nodes", get(projects::list_nodes))
        .route("/projects/{id}/nodes/prune", post(projects::prune_nodes))
        .route(
            "/projects/{id}/nodes/{node_id}",
            put(projects::upsert_node).delete(projects::delete_node),
        )
        .route("/fs/browse", get(projects::browse))
}
