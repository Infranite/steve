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
    ProjectNodeBindingsResponse, ProjectNodeCandidate, PruneProjectNodeBindingsResponse,
    UpsertProjectNodeBindingRequest,
};

use super::misc::FAST;
use super::{
    ApiResult, AppState, Ctx, Noun, Patch, check_len, json_body, ok, own, own_bot, own_skill,
};
use crate::config::home_dir;
use crate::error::ApiError;
use crate::js;
use crate::wire::store::{NewProject, Obj};
use crate::wire::workspaces::PlacementError;

const MAX_PRE_MERGE_RULES: usize = 20;
const MAX_PRE_MERGE_RULE_NAME_LEN: usize = 80;
const MAX_PRE_MERGE_PATH_LEN: usize = 300;
const MAX_PRE_MERGE_GLOBS: usize = 20;
const MAX_PRE_MERGE_GLOB_LEN: usize = 200;
const MAX_PRE_MERGE_INSTRUCTION_LEN: usize = 2000;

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
    #[serde(default)]
    build_artifact_paths: Vec<String>,
}

impl Registration {
    pub(super) fn check(&self, bad: &mut Vec<String>) {
        if !check_len(&self.name, 1, 40) {
            bad.push("name".into());
        }
        if !check_len(&self.description, 0, 1000) {
            bad.push("description".into());
        }
        if steve_store::validate_build_artifact_paths(&self.build_artifact_paths).is_err() {
            bad.push("build_artifact_paths".into());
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
            build_artifact_paths,
        } = self;
        let build_artifact_paths =
            steve_store::validate_build_artifact_paths(&build_artifact_paths)
                .map_err(|_| ApiError::Invalid(vec!["build_artifact_paths".into()]))?;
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
                    build_artifact_paths,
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
    #[serde(default)]
    default_branch: Patch<String>,
    archived: Option<bool>,
    #[serde(default)]
    release: Patch<Value>,
    build_artifact_paths: Option<Vec<String>>,
    #[serde(default)]
    review_skill_id: Patch<String>,
    pre_merge_checks: Option<Vec<steve_types::PreMergeCheckRule>>,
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
    let (i, ws, me) = (id.clone(), c.ws.clone(), c.me.clone());
    let req: PatchBody = json_body(&b)?;
    let touches_default_branch = !matches!(req.default_branch, Patch::Missing);
    let (existing, is_ws_owner) = st
        .read(move |r| {
            let proj = own(r.project_get(&i)?, &ws, Noun::Project)?;
            let owner = if touches_default_branch {
                r.0.read::<_, StoreError>(|tx| Members::new(tx).is_owner(&ws, &me))
                    .map_err(|e| ApiError::internal(e.to_string()))?
            } else {
                true
            };
            Ok((proj, owner))
        })
        .await?;
    let release_action: Option<&'static str> = match &req.release {
        Patch::Missing => None,
        Patch::Value(None) => Some("clear"),
        Patch::Value(Some(_)) => Some("update"),
    };
    let review_config_changed =
        !matches!(req.review_skill_id, Patch::Missing) || req.pre_merge_checks.is_some();
    let owner_gated = release_action.is_some() || review_config_changed;
    if owner_gated
        && (steve_store::base::Viewer::bare(&c.ws, &c.me).is_service() || !super::is_hub_admin(&c))
    {
        if let Some(action) = release_action {
            record_release_config_metric(action, "forbidden");
        }
        return Err(ApiError::Json(
            403,
            steve_i18n::t!("hub.project.release_owner_only"),
        ));
    }
    if touches_default_branch && !is_ws_owner {
        return Err(ApiError::Json(
            403,
            steve_i18n::t!("hub.project.integration_branch_owner_only"),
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
    let mut default_branch_audit: Option<(&'static str, Value)> = None;
    if let Some(opt_branch) = req.default_branch.into_option() {
        let cleaned = opt_branch
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match cleaned {
            Some(_) if existing.get("kind").and_then(Value::as_str) != Some("git") => {
                bad.push("default_branch (git projects only)".into());
            }
            Some(branch) => {
                if let Err(err) = steve_types::validate_git_branch_name(branch) {
                    bad.push(format!("default_branch ({err})"));
                } else {
                    p.insert("default_branch".into(), json!(branch));
                    default_branch_audit = Some((
                        "project.default_branch.update",
                        json!({ "default_branch": branch }),
                    ));
                }
            }
            None => {
                p.insert("default_branch".into(), Value::Null);
                default_branch_audit = Some((
                    "project.default_branch.clear",
                    json!({ "default_branch": Value::Null }),
                ));
            }
        }
    }
    if let Some(x) = req.archived {
        p.insert("archived".into(), json!(x));
    }
    if let Some(paths) = req.build_artifact_paths {
        match steve_store::validate_build_artifact_paths(&paths) {
            Ok(cleaned) => {
                p.insert("build_artifact_paths".into(), json!(cleaned));
            }
            Err(_) => bad.push("build_artifact_paths".into()),
        }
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
    match req.review_skill_id {
        Patch::Missing => {}
        Patch::Value(None) => {
            p.insert("review_skill_id".into(), Value::Null);
        }
        Patch::Value(Some(sid)) => {
            let trimmed = sid.trim().to_string();
            if trimmed.is_empty() {
                p.insert("review_skill_id".into(), Value::Null);
            } else if !check_len(&trimmed, 1, 100) {
                bad.push("review_skill_id".into());
            } else {
                p.insert("review_skill_id".into(), json!(trimmed));
            }
        }
    }
    if let Some(checks) = req.pre_merge_checks {
        if checks.len() > MAX_PRE_MERGE_RULES || !validate_pre_merge_checks(&checks) {
            bad.push("pre_merge_checks".into());
        } else {
            p.insert("pre_merge_checks".into(), json!(checks));
        }
    }
    if !bad.is_empty() {
        if let Some(action) = release_action {
            record_release_config_metric(action, "invalid");
        }
        return Err(ApiError::Invalid(bad));
    }
    let review_detail = review_config_changed.then(|| {
        json!({
            "review_skill_id": p.get("review_skill_id").cloned().unwrap_or(Value::Null),
            "pre_merge_checks_updated": p.contains_key("pre_merge_checks"),
        })
    });
    let resp = st
        .write(move |r| {
            if owner_gated {
                let is_release_owner =
                    r.0.read::<_, StoreError>(|tx| {
                        steve_store::approval::release_owner(tx, &c.ws, &c.me)
                    })
                    .map_err(|e| ApiError::internal(e.to_string()))?;
                if !is_release_owner {
                    if let Some(action) = release_action {
                        record_release_config_metric(action, "forbidden");
                    }
                    return Err(ApiError::Json(
                        403,
                        steve_i18n::t!("hub.project.release_owner_only"),
                    ));
                }
            }
            if touches_default_branch
                && !r
                    .0
                    .read::<_, StoreError>(|tx| Members::new(tx).is_owner(&c.ws, &c.me))
                    .map_err(|e| ApiError::internal(e.to_string()))?
            {
                return Err(ApiError::Json(
                    403,
                    steve_i18n::t!("hub.project.integration_branch_owner_only"),
                ));
            }
            if let Some(Value::String(bot)) = p.get("default_bot")
                && !bot.is_empty()
            {
                own_bot(r, bot, &c.ws)?;
            }
            if let Some(Value::String(sid)) = p.get("review_skill_id")
                && !sid.is_empty()
            {
                own_skill(r, sid, &c.ws)?;
            }
            let updated = r.project_patch(&id, &p, &c.me)?;
            if let Some((audit_action, detail)) = default_branch_audit {
                r.audit(&c.me, audit_action, &id, &detail, &c.ws)?;
            }
            if let Some((audit_action, detail)) = release_audit {
                r.audit(&c.me, audit_action, &id, &detail, &c.ws)?;
            }
            if let Some(detail) = review_detail {
                r.audit(&c.me, "project.review_config.update", &id, &detail, &c.ws)?;
            }
            if let Some(action) = release_action {
                record_release_config_metric(action, "ok");
            }
            ok(Value::Object(updated))
        })
        .await?;
    Ok(resp)
}

fn validate_pre_merge_checks(rules: &[steve_types::PreMergeCheckRule]) -> bool {
    rules.iter().all(|rule| match rule {
        steve_types::PreMergeCheckRule::MonotonicLockFile {
            name,
            path,
            line_regex,
        } => {
            check_len(name, 1, MAX_PRE_MERGE_RULE_NAME_LEN)
                && check_len(path, 1, MAX_PRE_MERGE_PATH_LEN)
                && !path.starts_with('/')
                && !path.contains("..")
                && steve_flow::change_request::pre_merge::compile_pre_merge_regex(name, line_regex)
                    .is_ok()
        }
        steve_types::PreMergeCheckRule::ReviewRequirement {
            name,
            path_globs,
            instruction,
        } => {
            check_len(name, 1, MAX_PRE_MERGE_RULE_NAME_LEN)
                && path_globs.len() <= MAX_PRE_MERGE_GLOBS
                && path_globs
                    .iter()
                    .all(|g| check_len(g, 1, MAX_PRE_MERGE_GLOB_LEN))
                && check_len(instruction, 1, MAX_PRE_MERGE_INSTRUCTION_LEN)
        }
    })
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

pub(crate) fn require_fs_owner(c: &Ctx) -> Result<(), ApiError> {
    if super::is_hub_admin(c) {
        Ok(())
    } else {
        Err(ApiError::Json(
            403,
            steve_i18n::t!("hub.project.browse_owner_only"),
        ))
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
                let editable = Members::new(r).is_owner(&ws, &me)?;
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
        let out: Result<Vec<String>, crate::wire::project_access::BindingWriteError> =
            store.write(|tx| {
                if !Members::new(tx).is_owner(&c.ws, &c.me)? {
                    return Err(ApiError::Json(
                        403,
                        steve_i18n::t!("hub.project.binding_owner_only"),
                    )
                    .into());
                }
                let Some(proj) = steve_store::projects::project(tx, &c.ws, &id)? else {
                    return Err(ApiError::not_found(Noun::Project.missing()).into());
                };
                if proj.archived {
                    return Err(ApiError::Json(
                        409,
                        steve_i18n::t!("hub.project.binding_archived"),
                    )
                    .into());
                }
                let removed = steve_store::projects::prune_unavailable_bindings(
                    tx,
                    &c.ws,
                    &id,
                    &visible_ids,
                    Some(&c.me),
                )?;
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

/// `PUT /api/projects/{id}/nodes/{node_id}`: verify live repository access and bind/update one Node (owner-only).
pub async fn upsert_node(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path((id, node_id)): Path<(String, String)>,
    b: Bytes,
) -> ApiResult {
    let result = async {
        let req: UpsertProjectNodeBindingRequest = json_body(&b)?;
        let binding = crate::wire::project_access::ProjectAccessService::from_state(&st)
            .bind_node(&c, &id, &node_id, req)
            .await?;
        Ok(Json(binding).into_response())
    }
    .await;
    record_binding_metric("bind", result.is_ok());
    result
}

/// `POST /api/projects/{id}/nodes/{node_id}/verify`: owner-triggered live repository access re-check.
pub async fn verify_node(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path((id, node_id)): Path<(String, String)>,
) -> ApiResult {
    let result = async {
        let binding = crate::wire::project_access::ProjectAccessService::from_state(&st)
            .verify_binding(&c, &id, &node_id)
            .await?;
        Ok(Json(binding).into_response())
    }
    .await;
    record_binding_metric("verify", result.is_ok());
    result
}

/// `DELETE /api/projects/{id}/nodes/{node_id}`: unbind a Node from a project (owner-only).
pub async fn delete_node(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path((id, node_id)): Path<(String, String)>,
) -> ApiResult {
    let result = async {
        crate::wire::project_access::ProjectAccessService::from_state(&st)
            .unbind_node(&c, &id, &node_id)
            .await?;
        ok(json!({ "ok": true }))
    }
    .await;
    record_binding_metric("unbind", result.is_ok());
    result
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
        .route(
            "/projects/{id}/nodes/{node_id}/verify",
            post(projects::verify_node),
        )
        .route("/fs/browse", get(projects::browse))
}
