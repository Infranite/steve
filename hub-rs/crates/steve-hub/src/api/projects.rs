//! `/api/projects*` and `/api/fs/browse`.
//!
//! All host directory browsing, existence checks, git detection, root registration, and README
//! reads go through the target Node (colocated local Node or authorized paired remote Node) over
//! `steve-node-api`; the Hub never touches project directories on disk.

use std::collections::HashMap;
use std::path::Path as FsPath;
use std::sync::Arc;

use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::response::IntoResponse;
use serde_json::{Value, json};
use steve_node_api::{self as na, Discovery as _};
use steve_store::{Members, StoreError};
use steve_types::{
    ProjectNodeAccessStatus, ProjectNodeBindingMode, ProjectNodeBindingStatus,
    ProjectNodeBindingsResponse, ProjectNodeCandidate, PruneProjectNodeBindingsResponse,
    UpsertProjectNodeBindingRequest,
};

use super::misc::FAST;
use super::{ApiResult, AppState, Ctx, Noun, Patch, check_len, json_body, ok, own, own_bot};
use crate::config::home_dir;
use crate::error::ApiError;
use crate::js;
use crate::wire::store::{NewProject, Obj};
use crate::wire::workspaces::PlacementError;

/// Maximum accepted project display name length (bytes).
const MAX_PROJECT_NAME_LEN: usize = 40;
/// Maximum accepted project description length (bytes).
const MAX_PROJECT_DESC_LEN: usize = 1000;
/// Maximum accepted project directory path length (bytes).
const MAX_PROJECT_PATH_LEN: usize = 4096;
/// Maximum accepted project release script command length (bytes).
const MAX_RELEASE_CMD_LEN: usize = 2000;
/// Timeout (ms) for LLM project directory description generation.
const DESCRIBE_LLM_TIMEOUT_MS: u64 = 60_000;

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

pub(super) struct TargetNode {
    pub(super) node: Arc<dyn na::Node>,
    /// Persisted `projects.device_id` (`"hub"` for local, `<node_id>` for remote).
    pub(super) device_id: String,
    /// Execution Node ID (`"local"` for local, `<node_id>` for remote).
    pub(super) node_id: String,
    pub(super) is_remote: bool,
}

/// Resolve and authorize the target Node (colocated local Node or an authorized paired remote Node)
/// for project browsing, description, creation, setup, or restore.
///
/// Anti-enumeration (#744-B7): unknown or other users' remote Nodes always return 404 before
/// probing capabilities or touching the remote fleet.
pub(super) async fn resolve_project_node(
    st: &AppState,
    c: &Ctx,
    node_arg: Option<&str>,
    require_project_ops: bool,
) -> Result<TargetNode, ApiError> {
    match node_arg.map(str::trim) {
        None | Some("" | "hub" | "local") => {
            require_fs_owner(c)?;
            let node = local_node(st)?;
            Ok(TargetNode {
                node,
                device_id: "hub".into(),
                node_id: "local".into(),
                is_remote: false,
            })
        }
        Some(raw) => {
            let nid = na::NodeId::new(raw).map_err(|_| ApiError::Invalid(vec!["node".into()]))?;
            let store = st.backend.0.clone();
            let (ws, me, nid_str) = (c.ws.clone(), c.me.clone(), nid.as_str().to_owned());
            super::blocking(move || -> Result<(), ApiError> {
                let res: Result<Result<(), ApiError>, StoreError> = store.read(|r| {
                    if !Members::new(r).is_owner(&ws, &me)? {
                        return Ok(Err(ApiError::Json(
                            403,
                            steve_i18n::t!("hub.project.binding_owner_only"),
                        )));
                    }
                    if steve_store::node_directory::owner(r, &nid_str)?.as_deref()
                        != Some(me.as_str())
                    {
                        return Ok(Err(ApiError::not_found(steve_i18n::t!(
                            "hub.project.binding_node_not_found"
                        ))));
                    }
                    match crate::wire::node_binding::remote_refusal(r, &nid_str, &ws)? {
                        None => Ok(Ok(())),
                        Some(crate::wire::node_binding::RemoteRefusal::Shared) => Ok(Err(
                            ApiError::Json(403, steve_i18n::t!("hub.node.remote.shared")),
                        )),
                        Some(crate::wire::node_binding::RemoteRefusal::Inactive) => {
                            Ok(Err(ApiError::Json(
                                409,
                                steve_i18n::t!("hub.project.binding_node_inactive"),
                            )))
                        }
                        Some(crate::wire::node_binding::RemoteRefusal::NotOwner) => {
                            Ok(Err(ApiError::not_found(steve_i18n::t!(
                                "hub.project.binding_node_not_found"
                            ))))
                        }
                    }
                });
                res.map_err(|e| ApiError::internal(e.to_string()))?
            })
            .await?;

            let fleet = st
                .workspaces
                .as_ref()
                .and_then(|w| w.fleet().cloned())
                .or_else(|| st.nodes.as_ref().map(|n| n.fleet.clone()))
                .ok_or_else(offline)?;
            let remote = fleet.remote(&nid);
            if remote.generation().is_none() {
                return Err(offline());
            }
            if require_project_ops {
                let caps = match remote.cached_capabilities() {
                    Some(caps) => caps,
                    None => remote.probe(false).await.map_err(map_node_err)?,
                };
                if !caps.supports_project_ops() {
                    if caps.supports_policy_control() {
                        return Err(ApiError::Json(
                            403,
                            steve_i18n::t!("hub.project.node_exec_disabled"),
                        ));
                    }
                    return Err(ApiError::Json(
                        409,
                        steve_i18n::t!("hub.project.node_upgrade_required"),
                    ));
                }
            }
            Ok(TargetNode {
                node: remote as Arc<dyn na::Node>,
                device_id: nid.as_str().to_owned(),
                node_id: nid.as_str().to_owned(),
                is_remote: true,
            })
        }
    }
}

/// Best-effort compensating `host.unregister_root` when a DB write fails after a remote root was
/// registered, skipped if any unarchived project still binds the same `(node_id, path)`.
pub(super) async fn compensate_unregister_root(
    st: &AppState,
    node: &Arc<dyn na::Node>,
    node_id: &str,
    path: &str,
) {
    let store = st.backend.0.clone();
    let (nid_q, path_q) = (node_id.to_owned(), path.to_owned());
    let in_use = super::blocking(move || {
        store
            .read(|r| steve_store::projects::has_active_project_using_dir(r, &nid_q, &path_q))
            .map_err(|e| ApiError::internal(e.to_string()))
    })
    .await;
    if !matches!(in_use, Ok(false)) {
        return;
    }
    if let Err(e) = node
        .unregister_root(na::UnregisterRootRequest {
            path: path.to_owned(),
        })
        .await
    {
        tracing::warn!(
            node = %node_id,
            path = %path,
            error = %e,
            "compensating remote unregister_root failed"
        );
    }
}

pub(super) fn record_project_register_metric(scope: &'static str, ok: bool) {
    metrics::counter!(
        "steve_project_register_total",
        "scope" => scope,
        "outcome" => if ok { "ok" } else { "error" }
    )
    .increment(1);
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

pub(super) struct SaveProjectTarget {
    pub(super) device_id: String,
    pub(super) node_id: Option<String>,
    pub(super) path: String,
    pub(super) git: bool,
    pub(super) remote_url: Option<String>,
    pub(super) default_branch: Option<String>,
}

impl Registration {
    pub(super) fn check(&self, bad: &mut Vec<String>) {
        if !check_len(&self.name, 1, MAX_PROJECT_NAME_LEN) {
            bad.push("name".into());
        }
        if !check_len(&self.description, 0, MAX_PROJECT_DESC_LEN) {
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
        target: SaveProjectTarget,
    ) -> Result<Value, ApiError> {
        let Self {
            name,
            description,
            worktree,
            default_bot,
        } = self;
        let SaveProjectTarget {
            device_id,
            node_id,
            path,
            git,
            remote_url,
            default_branch,
        } = target;
        st.write(move |r| {
            if !path.is_empty()
                && let Some(nid) = node_id.as_deref()
                && r.project_node_path_owner(&c.ws, nid, &path, None)?
                    .is_some()
            {
                return Err(already_project());
            }
            if let Some(url) = remote_url.as_deref()
                && r.project_active_remote_owner(&c.ws, url, None)?.is_some()
            {
                return Err(already_remote());
            }
            let x = r.project_create(
                &c.ws,
                &NewProject {
                    name,
                    description,
                    device_id: device_id.clone(),
                    path: path.clone(),
                    kind: if git { "git" } else { "dir" }.into(),
                    worktree: git && worktree.unwrap_or(true),
                    default_bot,
                    release: None,
                    remote_url: remote_url.clone(),
                    default_branch,
                },
            )?;
            let id = x
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if let Some(nid) = node_id.as_deref()
                && !path.is_empty()
            {
                let verified_at = steve_store::now();
                let next_check_at = verified_at
                    .saturating_add(crate::wire::project_access::VERIFIED_RECHECK_INTERVAL_MS);
                let _ = r.0.write::<_, StoreError>(|tx| {
                    let _ = steve_store::projects::update_binding_access(
                        tx,
                        &steve_store::projects::UpdateProjectNodeBindingAccess {
                            workspace_id: &c.ws,
                            project_id: &id,
                            node_id: nid,
                            status: ProjectNodeBindingStatus::Active,
                            path: Some(&path),
                            access_status: ProjectNodeAccessStatus::Verified,
                            access_reason: None,
                            access_detail: None,
                            verified_at: Some(verified_at),
                            next_check_at: Some(next_check_at),
                            decision_id: None,
                        },
                    )?;
                    Ok(())
                });
            }
            r.audit(
                &c.me,
                "project.create",
                &id,
                &json!({ "device_id": device_id, "path": path, "remote_url": remote_url }),
                &c.ws,
            )?;
            Ok(Value::Object(x))
        })
        .await
    }
}

pub(super) fn already_project() -> ApiError {
    ApiError::bad_request(steve_i18n::t!("hub.project.already_project"))
}

fn already_remote() -> ApiError {
    ApiError::bad_request(steve_i18n::t!("hub.project.already_remote"))
}

#[derive(serde::Deserialize)]
struct CreateBody {
    #[serde(flatten)]
    registration: Registration,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    node: Option<String>,
    #[serde(default)]
    remote_url: Option<String>,
    #[serde(default)]
    default_branch: Option<String>,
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
    #[serde(default)]
    remote_url: Patch<String>,
    #[serde(default)]
    default_branch: Patch<String>,
}

#[derive(serde::Deserialize)]
struct ReleaseIn {
    kind: String,
    cmd: String,
}

#[derive(serde::Deserialize)]
struct DescribeBody {
    path: String,
    #[serde(default)]
    node: Option<String>,
}

async fn ensure_workspace_owner(st: &AppState, c: &Ctx) -> Result<(), ApiError> {
    let store = st.backend.0.clone();
    let (ws, me) = (c.ws.clone(), c.me.clone());
    let is_owner = super::blocking(move || {
        store
            .read::<_, StoreError>(|r| Members::new(r).is_owner(&ws, &me))
            .map_err(|e| ApiError::internal(e.to_string()))
    })
    .await?;
    if !is_owner {
        return Err(ApiError::Json(
            403,
            steve_i18n::t!("hub.project.binding_owner_only"),
        ));
    }
    Ok(())
}

pub async fn create(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    let req: CreateBody = json_body(&b)?;
    let mut bad = Vec::new();
    req.registration.check(&mut bad);
    let raw_path = req
        .path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_owned);
    let remote_url = req
        .remote_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_owned);
    let default_branch = req
        .default_branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(str::to_owned);
    if raw_path.is_none() && remote_url.is_none() {
        bad.push("path".into());
    }
    if raw_path
        .as_deref()
        .is_some_and(|p| !check_len(p, 1, MAX_PROJECT_PATH_LEN))
    {
        bad.push("path".into());
    }
    if remote_url
        .as_deref()
        .is_some_and(|u| !check_len(u, 1, na::MAX_GIT_REMOTE_LEN))
    {
        bad.push("remote_url".into());
    }
    if default_branch
        .as_deref()
        .is_some_and(|br| !check_len(br, 1, na::MAX_GIT_BRANCH_LEN))
    {
        bad.push("default_branch".into());
    }
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }
    if let Some(url) = remote_url.as_deref()
        && na::validate_git_remote(url).is_err()
    {
        return Err(ApiError::bad_request(steve_i18n::t!(
            "hub.project.setup_remote"
        )));
    }
    if let Some(br) = default_branch.as_deref()
        && na::validate_git_branch(br).is_err()
    {
        return Err(ApiError::bad_request(steve_i18n::t!(
            "hub.project.setup_branch"
        )));
    }
    let CreateBody {
        registration, node, ..
    } = req;

    // Portable RemoteGit project (no initial directory checkout on any Node).
    let Some(raw) = raw_path else {
        if node
            .as_deref()
            .map(str::trim)
            .is_some_and(|n| !n.is_empty())
        {
            return Err(ApiError::Invalid(vec!["node".into()]));
        }
        let result = async {
            ensure_workspace_owner(&st, &c).await?;
            registration.validate(&st, &c).await?;
            let saved = registration
                .save(
                    &st,
                    c,
                    SaveProjectTarget {
                        device_id: String::new(),
                        node_id: None,
                        path: String::new(),
                        git: true,
                        remote_url,
                        default_branch,
                    },
                )
                .await?;
            ok(saved)
        }
        .await;
        record_project_register_metric("portable", result.is_ok());
        return result;
    };

    let scope = match node.as_deref().map(str::trim) {
        None | Some("" | "hub" | "local") => "local",
        Some(_) => "remote",
    };
    let result = async {
        let target = resolve_project_node(&st, &c, node.as_deref(), true).await?;
        registration.validate(&st, &c).await?;
        let info = target
            .node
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
        // Never expand a remote Node's path using the Hub's local $HOME (#744 SF#4).
        let raw_resolved = if !info.resolved_path.is_empty() {
            info.resolved_path
        } else if !target.is_remote {
            expand(&raw)
        } else {
            return Err(ApiError::bad_request(steve_i18n::t!(
                "hub.project.dir_missing",
                path = raw
            )));
        };
        let path = raw_resolved.trim_end_matches('/').to_owned();
        if path.is_empty()
            || (!target.is_remote
                && crate::wire::node_binding::root_id(FsPath::new(&path)).is_none())
        {
            return Err(ApiError::bad_request(steve_i18n::t!(
                "hub.project.binding_invalid_path"
            )));
        }

        // Pre-check duplicates before registering a root on a remote Node.
        let (ws_chk, nid_chk, path_chk, remote_chk) = (
            c.ws.clone(),
            target.node_id.clone(),
            path.clone(),
            remote_url.clone(),
        );
        st.read(move |r| {
            if r.project_node_path_owner(&ws_chk, &nid_chk, &path_chk, None)?
                .is_some()
            {
                return Err(already_project());
            }
            if let Some(url) = remote_chk.as_deref()
                && r.project_active_remote_owner(&ws_chk, url, None)?.is_some()
            {
                return Err(already_remote());
            }
            Ok(())
        })
        .await?;

        let (final_path, registered_remote) = if target.is_remote {
            let reg = target
                .node
                .register_root(na::RegisterRootRequest {
                    path,
                    display: String::new(),
                })
                .await
                .map_err(map_node_err)?;
            let canonical = reg.canonical_path.trim_end_matches('/').to_owned();
            if canonical.is_empty() {
                return Err(ApiError::bad_request(steve_i18n::t!(
                    "hub.project.binding_invalid_path"
                )));
            }
            (canonical, true)
        } else {
            (path, false)
        };

        let save_res = registration
            .save(
                &st,
                c,
                SaveProjectTarget {
                    device_id: target.device_id.clone(),
                    node_id: Some(target.node_id.clone()),
                    path: final_path.clone(),
                    git: info.git,
                    remote_url,
                    default_branch,
                },
            )
            .await;
        match save_res {
            Ok(project) => {
                if !target.is_remote
                    && let Some(ws) = st.workspaces.as_ref()
                {
                    let _ = ws.refresh_roots();
                }
                ok(project)
            }
            Err(err) => {
                if target.is_remote && registered_remote {
                    compensate_unregister_root(&st, &target.node, &target.node_id, &final_path)
                        .await;
                }
                Err(err)
            }
        }
    }
    .await;
    record_project_register_metric(scope, result.is_ok());
    result
}

/// Rejects ASCII control characters (`\0`, `\r`, `\n`) in release script commands so approval card
/// displays and shell invocations cannot be spoofed or split across lines.
fn valid_release_cmd(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    check_len(trimmed, 1, MAX_RELEASE_CMD_LEN) && !trimmed.chars().any(char::is_control)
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
    let owner_required_change = req.archived.is_some()
        || !matches!(req.remote_url, Patch::Missing)
        || touches_default_branch;
    let (before, is_owner) = st
        .read(move |r| {
            let before = own(r.project_get(&i)?, &ws, Noun::Project)?;
            let is_owner = if owner_required_change {
                r.0.read::<_, StoreError>(|tx| Members::new(tx).is_owner(&ws, &me))
                    .map_err(|e| ApiError::internal(e.to_string()))?
            } else {
                true
            };
            Ok((before, is_owner))
        })
        .await?;
    let release_action: Option<&'static str> = match &req.release {
        Patch::Missing => None,
        Patch::Value(None) => Some("clear"),
        Patch::Value(Some(_)) => Some("update"),
    };
    if let Some(action) = release_action
        && (steve_store::base::Viewer::bare(&c.ws, &c.me).is_service() || !super::is_hub_admin(&c))
    {
        record_release_config_metric(action, "forbidden");
        return Err(ApiError::Json(
            403,
            steve_i18n::t!("hub.project.release_owner_only"),
        ));
    }
    if owner_required_change && !is_owner {
        return Err(ApiError::Json(
            403,
            if touches_default_branch {
                steve_i18n::t!("hub.project.integration_branch_owner_only")
            } else {
                steve_i18n::t!("hub.project.binding_owner_only")
            },
        ));
    }
    let mut bad = Vec::new();
    let mut p = Obj::new();
    if let Some(x) = req.name {
        if !check_len(&x, 1, MAX_PROJECT_NAME_LEN) {
            bad.push("name".into());
        } else {
            p.insert("name".into(), json!(x));
        }
    }
    if let Some(x) = req.description {
        if !check_len(&x, 0, MAX_PROJECT_DESC_LEN) {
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
            Some(_) if before.get("kind").and_then(Value::as_str) != Some("git") => {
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
    let remote_url_changed = !matches!(req.remote_url, Patch::Missing);
    let next_remote_url: Option<String> = match req.remote_url {
        Patch::Missing => before
            .get("remote_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        Patch::Value(None) => {
            p.insert("remote_url".into(), Value::Null);
            None
        }
        Patch::Value(Some(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                p.insert("remote_url".into(), Value::Null);
                None
            } else if !check_len(trimmed, 1, na::MAX_GIT_REMOTE_LEN)
                || na::validate_git_remote(trimmed).is_err()
            {
                bad.push("remote_url".into());
                None
            } else {
                p.insert("remote_url".into(), json!(trimmed));
                Some(trimmed.to_owned())
            }
        }
    };
    if !bad.is_empty() {
        if let Some(action) = release_action {
            record_release_config_metric(action, "invalid");
        }
        return Err(ApiError::Invalid(bad));
    }

    let before_archived = before
        .get("archived")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let next_archived = req.archived.unwrap_or(before_archived);
    let archiving = !before_archived && req.archived == Some(true);
    let restoring = before_archived && req.archived == Some(false);

    // Collect remote directory bindings to unregister on archive or re-register on restore.
    // On restore, only re-register currently `Active` bindings on live workspace candidates so an
    // already-`Invalid` binding or stale/revoked Node binding never makes an archived project
    // permanently unrestorable; active-but-offline workspace Nodes still fail closed (503).
    let remote_dirs: Vec<(String, String)> = if archiving || restoring {
        let store = st.backend.0.clone();
        let (ws_q, pid_q) = (c.ws.clone(), id.clone());
        super::blocking(move || {
            store
                .read::<_, StoreError>(|r| {
                    let visible_ids: std::collections::HashSet<String> = if restoring {
                        steve_store::node_directory::workspace_candidates(r, &ws_q)?
                            .into_iter()
                            .map(|n| n.id)
                            .collect()
                    } else {
                        std::collections::HashSet::new()
                    };
                    let rows = steve_store::projects::bindings(r, &ws_q, &pid_q)?;
                    Ok(rows
                        .into_iter()
                        .filter(|b| {
                            b.node_id.as_str() != "local"
                                && (!restoring || visible_ids.contains(b.node_id.as_str()))
                                && b.mode == ProjectNodeBindingMode::Directory
                                && if restoring {
                                    b.status == ProjectNodeBindingStatus::Active
                                } else {
                                    matches!(
                                        b.status,
                                        ProjectNodeBindingStatus::Active
                                            | ProjectNodeBindingStatus::Invalid
                                    )
                                }
                        })
                        .filter_map(|b| {
                            let path = b.path.filter(|p| p.starts_with('/'))?;
                            Some((b.node_id.to_string(), path))
                        })
                        .collect())
                })
                .map_err(|e| ApiError::internal(e.to_string()))
        })
        .await?
    } else {
        vec![]
    };

    // Restore: re-register remote directory roots BEFORE committing `archived = false` and reject
    // any symlink/canonical resolution drift with 409 `invalid_target` + compensating unregister.
    let mut registered_for_restore: Vec<(Arc<dyn na::Node>, String, String)> = Vec::new();
    if restoring {
        for (node_id, path) in &remote_dirs {
            let target = match resolve_project_node(&st, &c, Some(node_id), true).await {
                Ok(t) => t,
                Err(e) => {
                    for (n, nid, rp) in registered_for_restore {
                        compensate_unregister_root(&st, &n, &nid, &rp).await;
                    }
                    return Err(e);
                }
            };
            match target
                .node
                .register_root(na::RegisterRootRequest {
                    path: path.clone(),
                    display: String::new(),
                })
                .await
                .map_err(map_node_err)
            {
                Ok(reg) => {
                    let canonical = reg.canonical_path.trim_end_matches('/').to_owned();
                    let expected = path.trim_end_matches('/');
                    if canonical.is_empty() || canonical != expected {
                        if !canonical.is_empty() {
                            compensate_unregister_root(
                                &st,
                                &target.node,
                                &target.node_id,
                                &canonical,
                            )
                            .await;
                        }
                        for (n, nid, rp) in registered_for_restore {
                            compensate_unregister_root(&st, &n, &nid, &rp).await;
                        }
                        return Err(ApiError::Json(
                            409,
                            steve_i18n::t!("hub.project.access.invalid_target"),
                        ));
                    }
                    registered_for_restore.push((target.node, target.node_id, canonical));
                }
                Err(e) => {
                    for (n, nid, rp) in registered_for_restore {
                        compensate_unregister_root(&st, &n, &nid, &rp).await;
                    }
                    return Err(e);
                }
            }
        }
    }

    let check_remote_dup = !next_archived && (remote_url_changed || restoring);
    let patch_res = st
        .write(move |r| {
            if owner_required_change {
                let owner_now =
                    r.0.read::<_, StoreError>(|tx| Members::new(tx).is_owner(&c.ws, &c.me))
                        .map_err(|e| ApiError::internal(e.to_string()))?;
                if !owner_now {
                    return Err(ApiError::Json(
                        403,
                        if touches_default_branch {
                            steve_i18n::t!("hub.project.integration_branch_owner_only")
                        } else {
                            steve_i18n::t!("hub.project.binding_owner_only")
                        },
                    ));
                }
            }
            if check_remote_dup
                && let Some(url) = next_remote_url.as_deref()
                && r.project_active_remote_owner(&c.ws, url, Some(&id))?
                    .is_some()
            {
                return Err(already_remote());
            }
            if let Some(action) = release_action {
                let is_release_owner =
                    r.0.read::<_, StoreError>(|tx| {
                        steve_store::approval::release_owner(tx, &c.ws, &c.me)
                    })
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
            if let Some((audit_action, detail)) = default_branch_audit {
                r.audit(&c.me, audit_action, &id, &detail, &c.ws)?;
            }
            if let Some((audit_action, detail)) = release_audit {
                r.audit(&c.me, audit_action, &id, &detail, &c.ws)?;
            }
            if let Some(action) = release_action {
                record_release_config_metric(action, "ok");
            }
            ok(Value::Object(updated))
        })
        .await;
    let resp = match patch_res {
        Ok(resp) => resp,
        Err(e) => {
            for (n, nid, rp) in registered_for_restore {
                compensate_unregister_root(&st, &n, &nid, &rp).await;
            }
            return Err(e);
        }
    };

    if archiving {
        let access = crate::wire::project_access::ProjectAccessService::from_state(&st);
        for (node_id, path) in remote_dirs {
            access
                .best_effort_remote_unregister_root(&node_id, &path)
                .await;
        }
    }
    Ok(resp)
}

/// Let Steve draft a description from what is in the directory (read on the target Node).
pub async fn describe(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    let req: DescribeBody = json_body(&b)?;
    if req.path.is_empty() || !check_len(&req.path, 1, MAX_PROJECT_PATH_LEN) {
        return Err(ApiError::Invalid(vec!["path".into()]));
    }
    let raw = req.path;
    let missing = || ApiError::bad_request(steve_i18n::t!("hub.project.dir_missing", path = raw));
    let target = resolve_project_node(&st, &c, req.node.as_deref(), true).await?;
    let info = target
        .node
        .describe_dir(na::DescribeDirRequest {
            path: raw.clone(),
            with_readme: true,
        })
        .await
        .map_err(map_node_err)?;
    if !info.exists || !info.is_dir {
        return Err(missing());
    }
    let path = if !info.resolved_path.is_empty() {
        info.resolved_path
    } else if !target.is_remote {
        expand(&raw)
    } else {
        raw.clone()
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
        .claude_print("title", &c.ws, &prompt, FAST, DESCRIBE_LLM_TIMEOUT_MS)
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

/// The directory chooser of a new project: delegated to the target Node (`browse_dir` RPC).
pub async fn browse(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    let target = resolve_project_node(&st, &c, q.get("node").map(String::as_str), true).await?;
    let raw = q.get("path").cloned().unwrap_or_default();
    let resp = target
        .node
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
