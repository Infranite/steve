//! `/api/projects*` and `/api/fs/browse`.
//!
//! All host directory browsing, existence checks, git detection, root registration, and README
//! reads go through the target Node (colocated local Node or authorized paired remote Node) over
//! `steve-node-api`; the Hub never touches project directories on disk.

use std::collections::{BTreeMap, HashMap, HashSet};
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
    ProjectNodeAccessReason, ProjectNodeAccessStatus, ProjectNodeBindingMode,
    ProjectNodeBindingStatus, ProjectNodeBindingsResponse, ProjectNodeCandidate,
    PruneProjectNodeBindingsResponse, UpsertProjectNodeBindingRequest,
};

use super::misc::FAST;
use super::{ApiResult, AppState, Ctx, Noun, Patch, check_len, json_body, ok, own_bot};
use crate::config::home_dir;
use crate::error::ApiError;
use crate::js;
use crate::wire::project_access::BindingWriteError;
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
/// Maximum declarative pre-merge check rules allowed on one project.
const MAX_PRE_MERGE_RULES: usize = 20;
const MAX_PRE_MERGE_RULE_NAME_LEN: usize = 80;
const MAX_PRE_MERGE_PATH_LEN: usize = 300;
const MAX_PRE_MERGE_GLOBS: usize = 20;
const MAX_PRE_MERGE_GLOB_LEN: usize = 200;
const MAX_PRE_MERGE_INSTRUCTION_LEN: usize = 2000;
const MAX_REVIEW_SKILL_ID_LEN: usize = 100;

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

/// Structured Git remote URL validation for project registration, patching, and clone setup.
/// Rejects `ext::` helpers, control characters, oversized/option-like values, and HTTP(S) URLs
/// carrying embedded `userinfo` credentials (`user:pass@` or `token@`) with HTTP 400.
pub(super) fn validate_project_remote_url(raw: &str) -> Result<String, ApiError> {
    let invalid = || ApiError::bad_request(steve_i18n::t!("hub.project.setup_remote"));
    let trimmed = na::validate_git_remote(raw).map_err(|_| invalid())?;
    let is_http = trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || trimmed
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"));
    if is_http {
        let parsed = reqwest::Url::parse(&trimmed).map_err(|_| invalid())?;
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(invalid());
        }
    }
    Ok(trimmed)
}

/// Re-verify live DB authorization and H1 workspace-isolation rules for targeting remote `nid`.
/// Anti-enumeration (#744-B7): unknown or other users' Nodes return 404 before exposing status.
pub(super) fn check_remote_project_node_auth(
    r: &mut impl steve_store::Read,
    ws: &str,
    me: &str,
    nid: &str,
) -> Result<(), BindingWriteError> {
    if !Members::new(r).is_owner(ws, me)? {
        return Err(ApiError::Json(403, steve_i18n::t!("hub.project.binding_owner_only")).into());
    }
    if steve_store::node_directory::owner(r, nid)?.as_deref() != Some(me) {
        return Err(
            ApiError::not_found(steve_i18n::t!("hub.project.binding_node_not_found")).into(),
        );
    }
    match crate::wire::node_binding::remote_refusal(r, nid, ws)? {
        None => Ok(()),
        Some(crate::wire::node_binding::RemoteRefusal::Shared) => {
            Err(ApiError::Json(403, steve_i18n::t!("hub.node.remote.shared")).into())
        }
        Some(crate::wire::node_binding::RemoteRefusal::Inactive) => {
            Err(ApiError::Json(409, steve_i18n::t!("hub.project.binding_node_inactive")).into())
        }
        Some(crate::wire::node_binding::RemoteRefusal::NotOwner) => {
            Err(ApiError::not_found(steve_i18n::t!("hub.project.binding_node_not_found")).into())
        }
    }
}

/// Re-verify live DB authorization (and H1 isolation for remote Nodes) before issuing privileged
/// side effects such as `host.register_root` after a slow clone or RPC.
pub(super) async fn recheck_project_node_auth(
    st: &AppState,
    c: &Ctx,
    target: &TargetNode,
) -> Result<(), ApiError> {
    let store = st.backend.0.clone();
    let (ws, me, nid, is_remote) = (
        c.ws.clone(),
        c.me.clone(),
        target.node_id.clone(),
        target.is_remote,
    );
    super::blocking(move || -> Result<(), ApiError> {
        let out: Result<(), BindingWriteError> = store.read(|r| {
            if is_remote {
                check_remote_project_node_auth(r, &ws, &me, &nid)
            } else if super::is_hub_admin_in_db(r, &me)? {
                Ok(())
            } else {
                Err(ApiError::Json(403, steve_i18n::t!("hub.project.browse_owner_only")).into())
            }
        });
        out.map_err(Into::into)
    })
    .await
}

fn has_live_local_binding(
    r: &mut impl steve_store::Read,
    ws: &str,
    project_id: &str,
) -> steve_store::Result<bool> {
    Ok(
        steve_store::projects::binding(r, ws, project_id, "local")?.is_some_and(|b| {
            matches!(
                b.status,
                ProjectNodeBindingStatus::Active | ProjectNodeBindingStatus::Invalid
            )
        }),
    )
}

async fn refresh_local_roots(st: &AppState) {
    if let Some(ws) = st.workspaces.clone() {
        match super::blocking(move || Ok(ws.refresh_roots())).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!("failed to refresh local workspace roots: {e}"),
            Err(e) => tracing::warn!("local workspace root refresh task failed: {e:?}"),
        }
    }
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
            let store = st.backend.0.clone();
            let me = c.me.clone();
            let is_admin = super::blocking(move || {
                store
                    .read(|r| super::is_hub_admin_in_db(r, &me))
                    .map_err(|e| ApiError::internal(e.to_string()))
            })
            .await?;
            if !is_admin {
                return Err(ApiError::Json(
                    403,
                    steve_i18n::t!("hub.project.browse_owner_only"),
                ));
            }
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
                let res: Result<(), BindingWriteError> =
                    store.read(|r| check_remote_project_node_auth(r, &ws, &me, &nid_str));
                res.map_err(Into::into)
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
    #[serde(default)]
    build_artifact_paths: Vec<String>,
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
        if steve_store::validate_build_artifact_paths(&self.build_artifact_paths).is_err() {
            bad.push("build_artifact_paths".into());
        }
    }

    pub(super) async fn validate(&self, st: &AppState, c: &Ctx) -> Result<(), ApiError> {
        if !self.build_artifact_paths.is_empty() {
            if steve_store::base::Viewer::bare(&c.ws, &c.me).is_service() || !super::is_hub_admin(c)
            {
                return Err(ApiError::Json(
                    403,
                    steve_i18n::t!("hub.project.release_owner_only"),
                ));
            }
            let ws = c.ws.clone();
            let me = c.me.clone();
            let allowed = st
                .read(move |r| {
                    let out: Result<bool, steve_store::StoreError> = r.0.read(|tx| {
                        Ok(steve_store::approval::release_owner(tx, &ws, &me)?
                            && super::is_hub_admin_in_db(tx, &me)?)
                    });
                    out.map_err(ApiError::from)
                })
                .await?;
            if !allowed {
                return Err(ApiError::Json(
                    403,
                    steve_i18n::t!("hub.project.release_owner_only"),
                ));
            }
        }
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
            build_artifact_paths,
        } = self;
        let build_artifact_paths =
            steve_store::validate_build_artifact_paths(&build_artifact_paths)
                .map_err(|_| ApiError::Invalid(vec!["build_artifact_paths".into()]))?;
        let SaveProjectTarget {
            device_id,
            node_id,
            path,
            git,
            remote_url,
            default_branch,
        } = target;
        st.write(move |r| {
            let out: Result<steve_store::Project, BindingWriteError> = r.0.write(|tx| {
                match node_id.as_deref() {
                    None => {
                        if !Members::new(tx).is_owner(&c.ws, &c.me)? {
                            return Err(ApiError::Json(
                                403,
                                steve_i18n::t!("hub.project.binding_owner_only"),
                            )
                            .into());
                        }
                    }
                    Some("local") => {
                        if !super::is_hub_admin_in_db(tx, &c.me)? {
                            return Err(ApiError::Json(
                                403,
                                steve_i18n::t!("hub.project.browse_owner_only"),
                            )
                            .into());
                        }
                    }
                    Some(nid) => {
                        check_remote_project_node_auth(tx, &c.ws, &c.me, nid)?;
                    }
                }
                if !build_artifact_paths.is_empty()
                    && (steve_store::base::Viewer::bare(&c.ws, &c.me).is_service()
                        || !super::is_hub_admin(&c)
                        || !steve_store::approval::release_owner(tx, &c.ws, &c.me)?
                        || !super::is_hub_admin_in_db(tx, &c.me)?)
                {
                    return Err(ApiError::Json(
                        403,
                        steve_i18n::t!("hub.project.release_owner_only"),
                    )
                    .into());
                }
                if let Some(bot) = default_bot.as_deref().filter(|b| !b.is_empty())
                    && !steve_store::BotRows(tx).serves(&c.ws, bot)?
                {
                    return Err(ApiError::not_found(Noun::Bot.missing()).into());
                }
                if !path.is_empty()
                    && let Some(nid) = node_id.as_deref()
                    && steve_store::projects::node_path_owner(tx, &c.ws, nid, &path, None)?
                        .is_some()
                {
                    return Err(already_project().into());
                }
                if let Some(url) = remote_url.as_deref()
                    && steve_store::projects::active_remote_owner(tx, &c.ws, url, None)?.is_some()
                {
                    return Err(already_remote().into());
                }
                let created = steve_store::projects::create_in(
                    tx,
                    &c.ws,
                    &steve_store::NewProject {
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
                        review_skill_id: None,
                        pre_merge_checks: Vec::new(),
                        build_artifact_paths,
                    },
                )?;
                if let Some(nid) = node_id.as_deref()
                    && !path.is_empty()
                {
                    let verified_at = steve_store::now();
                    let next_check_at = verified_at
                        .saturating_add(crate::wire::project_access::VERIFIED_RECHECK_INTERVAL_MS);
                    let updated_binding = steve_store::projects::update_binding_access(
                        tx,
                        &steve_store::projects::UpdateProjectNodeBindingAccess {
                            workspace_id: &c.ws,
                            project_id: &created.id,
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
                    if updated_binding.is_none() {
                        return Err(StoreError::Storage(
                            "project_node_binding missing immediately after project create".into(),
                        )
                        .into());
                    }
                }
                tx.audit(
                    &c.ws,
                    &c.me,
                    "project.create",
                    &created.id,
                    &json!({ "device_id": device_id, "path": path, "remote_url": remote_url }),
                )?;
                Ok(created)
            });
            let created = out.map_err(ApiError::from)?;
            serde_json::to_value(created).map_err(|e| ApiError::internal(e.to_string()))
        })
        .await
    }
}

pub(super) fn already_project() -> ApiError {
    ApiError::bad_request(steve_i18n::t!("hub.project.already_project"))
}

pub(super) fn already_remote() -> ApiError {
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
    build_artifact_paths: Option<Vec<String>>,
    #[serde(default)]
    remote_url: Patch<String>,
    #[serde(default)]
    default_branch: Patch<String>,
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
    if let Some(url) = remote_url.as_deref() {
        let _ = validate_project_remote_url(url)?;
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
        if !info.git && remote_url.is_none() && default_branch.is_some() {
            return Err(ApiError::Invalid(vec![
                "default_branch (git projects only)".into(),
            ]));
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
            if na::host_root_id(&canonical).is_none() {
                if !canonical.is_empty() {
                    compensate_unregister_root(&st, &target.node, &target.node_id, &canonical)
                        .await;
                }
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
                if !target.is_remote {
                    refresh_local_roots(&st).await;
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
    let touches_remote_url = !matches!(req.remote_url, Patch::Missing);
    let touches_default_branch = !matches!(req.default_branch, Patch::Missing);
    let touches_restore = req.archived == Some(false);
    let owner_required_change =
        req.archived.is_some() || touches_remote_url || touches_default_branch;
    let local_admin_sensitive = touches_remote_url || touches_default_branch || touches_restore;
    let release_action: Option<&'static str> = match &req.release {
        Patch::Missing => None,
        Patch::Value(None) => Some("clear"),
        Patch::Value(Some(_)) => Some("update"),
    };
    let review_config_changed =
        !matches!(req.review_skill_id, Patch::Missing) || req.pre_merge_checks.is_some();
    let artifact_paths_changed = req.build_artifact_paths.is_some();
    let owner_gated = release_action.is_some() || review_config_changed || artifact_paths_changed;
    let (before, is_owner, has_live_local, is_hub_admin) = st
        .read(move |r| {
            let out: Result<_, BindingWriteError> = r.0.read(|tx| {
                let before = steve_store::projects::get(tx, &i)?
                    .filter(|proj| proj.workspace_id == ws)
                    .ok_or_else(|| ApiError::not_found(Noun::Project.missing()))?;
                let is_owner = if owner_required_change {
                    Members::new(tx).is_owner(&ws, &me)?
                } else {
                    true
                };
                let has_live_local = if local_admin_sensitive {
                    has_live_local_binding(tx, &ws, &i)?
                } else {
                    false
                };
                let is_hub_admin = if owner_gated || has_live_local {
                    super::is_hub_admin_in_db(tx, &me)?
                } else {
                    true
                };
                Ok((before, is_owner, has_live_local, is_hub_admin))
            });
            out.map_err(ApiError::from)
        })
        .await?;
    if owner_gated
        && (steve_store::base::Viewer::bare(&c.ws, &c.me).is_service()
            || !super::is_hub_admin(&c)
            || !is_hub_admin)
    {
        if let Some(action) = release_action {
            record_release_config_metric(action, "forbidden");
        }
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
    if local_admin_sensitive && has_live_local && !is_hub_admin {
        return Err(ApiError::Json(
            403,
            steve_i18n::t!("hub.project.browse_owner_only"),
        ));
    }
    let mut bad = Vec::new();
    let mut patch = steve_store::ProjectPatch::default();
    if let Some(x) = req.name {
        if !check_len(&x, 1, MAX_PROJECT_NAME_LEN) {
            bad.push("name".into());
        } else {
            patch.name = Some(x);
        }
    }
    if let Some(x) = req.description {
        if !check_len(&x, 0, MAX_PROJECT_DESC_LEN) {
            bad.push("description".into());
        } else {
            let x = steve_store::seeded::stored(&x, steve_store::seeded::PROJECT[0].1).unwrap_or(x);
            patch.description = Some(x);
        }
    }
    if let Some(x) = req.worktree {
        patch.worktree = Some(x);
    }
    if let Some(x) = req.default_bot.into_option() {
        patch.default_bot = Some(x);
    }
    let mut setting_default_branch = false;
    let mut default_branch_audit: Option<(&'static str, Value)> = None;
    if let Some(opt_branch) = req.default_branch.into_option() {
        let cleaned = opt_branch
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match cleaned {
            Some(_) if before.kind != "git" => {
                bad.push("default_branch (git projects only)".into());
            }
            Some(branch) => {
                if let Err(err) = steve_types::validate_git_branch_name(branch) {
                    bad.push(format!("default_branch ({err})"));
                } else {
                    setting_default_branch = true;
                    patch.default_branch = Some(Some(branch.to_owned()));
                    default_branch_audit = Some((
                        "project.default_branch.update",
                        json!({ "default_branch": branch }),
                    ));
                }
            }
            None => {
                patch.default_branch = Some(None);
                default_branch_audit = Some((
                    "project.default_branch.clear",
                    json!({ "default_branch": Value::Null }),
                ));
            }
        }
    }
    if let Some(x) = req.archived {
        patch.archived = Some(x);
    }
    if let Some(paths) = req.build_artifact_paths {
        match steve_store::validate_build_artifact_paths(&paths) {
            Ok(cleaned) => {
                patch.build_artifact_paths = Some(cleaned);
            }
            Err(_) => bad.push("build_artifact_paths".into()),
        }
    }
    let mut release_audit: Option<(&'static str, Value)> = None;
    match req.release {
        Patch::Missing => {}
        Patch::Value(None) => {
            patch.release = Some(None);
            release_audit = Some(("project.release.clear", json!({ "release": Value::Null })));
        }
        Patch::Value(Some(v)) => match serde_json::from_value::<ReleaseIn>(v) {
            Ok(r) if r.kind == "script" && valid_release_cmd(&r.cmd) => {
                let cmd = r.cmd.trim().to_string();
                patch.release = Some(Some(steve_store::Release {
                    kind: r.kind,
                    cmd: cmd.clone(),
                }));
                release_audit = Some((
                    "project.release.update",
                    json!({ "kind": "script", "cmd": cmd }),
                ));
            }
            _ => bad.push("release".into()),
        },
    }
    match req.remote_url {
        Patch::Missing => {}
        Patch::Value(None) => {
            patch.remote_url = Some(None);
        }
        Patch::Value(Some(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                patch.remote_url = Some(None);
            } else if !check_len(trimmed, 1, na::MAX_GIT_REMOTE_LEN)
                || validate_project_remote_url(trimmed).is_err()
            {
                bad.push("remote_url".into());
            } else {
                patch.remote_url = Some(Some(trimmed.to_owned()));
            }
        }
    }
    match req.review_skill_id {
        Patch::Missing => {}
        Patch::Value(None) => {
            patch.review_skill_id = Some(None);
        }
        Patch::Value(Some(sid)) => {
            let trimmed = sid.trim().to_string();
            if trimmed.is_empty() {
                patch.review_skill_id = Some(None);
            } else if !check_len(&trimmed, 1, MAX_REVIEW_SKILL_ID_LEN) {
                bad.push("review_skill_id".into());
            } else {
                patch.review_skill_id = Some(Some(trimmed));
            }
        }
    }
    if let Some(checks) = req.pre_merge_checks {
        if checks.len() > MAX_PRE_MERGE_RULES || !validate_pre_merge_checks(&checks) {
            bad.push("pre_merge_checks".into());
        } else {
            patch.pre_merge_checks = Some(checks);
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
            "review_skill_id": patch.review_skill_id.as_ref().and_then(Option::as_deref),
            "pre_merge_checks_updated": patch.pre_merge_checks.is_some(),
        })
    });

    let before_archived = before.archived;
    let next_archived = req.archived.unwrap_or(before_archived);
    let archiving = !before_archived && req.archived == Some(true);
    let restoring = before_archived && req.archived == Some(false);

    // Restore: collect currently `Active` remote directory bindings on live workspace candidates
    // and re-register their roots BEFORE entering the atomic write transaction. Bindings whose
    // remote Nodes are unavailable (not in `visible_ids`, e.g. paused/revoked or workspace
    // temporarily shared) are skipped here and marked `Invalid (InvalidTarget)` inside the
    // write transaction so restore never leaves an unregistered `Active` remote root.
    let mut registered_for_restore: Vec<(Arc<dyn na::Node>, String, String)> = Vec::new();
    let mut registered_map: BTreeMap<String, String> = BTreeMap::new();
    if restoring {
        let store = st.backend.0.clone();
        let (ws_q, pid_q) = (c.ws.clone(), id.clone());
        let restore_dirs: Vec<(String, String)> = super::blocking(move || {
            store
                .read::<_, StoreError>(|r| {
                    let visible_ids: HashSet<String> =
                        steve_store::node_directory::workspace_candidates(r, &ws_q)?
                            .into_iter()
                            .map(|n| n.id)
                            .collect();
                    let rows = steve_store::projects::bindings(r, &ws_q, &pid_q)?;
                    Ok(rows
                        .into_iter()
                        .filter(|b| {
                            b.node_id.as_str() != "local"
                                && visible_ids.contains(b.node_id.as_str())
                                && b.mode == ProjectNodeBindingMode::Directory
                                && b.status == ProjectNodeBindingStatus::Active
                        })
                        .filter_map(|b| {
                            let path = b.path.filter(|p| p.starts_with('/'))?;
                            Some((b.node_id.to_string(), path))
                        })
                        .collect())
                })
                .map_err(|e| ApiError::internal(e.to_string()))
        })
        .await?;

        for (node_id, path) in &restore_dirs {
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
                    if na::host_root_id(&canonical).is_none() || canonical != expected {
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
                    registered_map.insert(target.node_id.clone(), canonical.clone());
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

    let check_remote_dup = !next_archived && (touches_remote_url || restoring);
    let actor = c.me.clone();
    let patch_res = st
        .write(move |r| {
            let out: Result<(steve_store::Project, Vec<(String, String)>, bool), BindingWriteError> =
                r.0.write(|tx| {
                    let cur = steve_store::projects::get(tx, &id)?
                        .filter(|proj| proj.workspace_id == c.ws)
                        .ok_or_else(|| ApiError::not_found(Noun::Project.missing()))?;
                    if cur.archived != before_archived {
                        return Err(ApiError::Json(
                            409,
                            steve_i18n::t!("hub.project.state_changed"),
                        )
                        .into());
                    }
                    if setting_default_branch && cur.kind != "git" {
                        return Err(ApiError::Invalid(vec![
                            "default_branch (git projects only)".into(),
                        ])
                        .into());
                    }
                    if owner_required_change && !Members::new(tx).is_owner(&c.ws, &c.me)? {
                        return Err(ApiError::Json(
                            403,
                            if touches_default_branch {
                                steve_i18n::t!("hub.project.integration_branch_owner_only")
                            } else {
                                steve_i18n::t!("hub.project.binding_owner_only")
                            },
                        )
                        .into());
                    }
                    let has_local_now = has_live_local_binding(tx, &c.ws, &id)?;
                    if local_admin_sensitive
                        && has_local_now
                        && !super::is_hub_admin_in_db(tx, &c.me)?
                    {
                        return Err(ApiError::Json(
                            403,
                            steve_i18n::t!("hub.project.browse_owner_only"),
                        )
                        .into());
                    }
                    if owner_gated
                        && (!steve_store::approval::release_owner(tx, &c.ws, &c.me)?
                            || !super::is_hub_admin_in_db(tx, &c.me)?)
                    {
                        if let Some(action) = release_action {
                            record_release_config_metric(action, "forbidden");
                        }
                        return Err(ApiError::Json(
                            403,
                            steve_i18n::t!("hub.project.release_owner_only"),
                        )
                        .into());
                    }
                    if let Some(bot) = patch.default_bot.as_ref().and_then(Option::as_deref)
                        && !bot.is_empty()
                        && !steve_store::BotRows(tx).serves(&c.ws, bot)?
                    {
                        return Err(ApiError::not_found(Noun::Bot.missing()).into());
                    }
                    if let Some(sid) = patch.review_skill_id.as_ref().and_then(Option::as_deref)
                        && !sid.is_empty()
                        && !steve_store::caps::skills::Skills(tx)
                            .get(sid)?
                            .is_some_and(|sk| sk.workspace_id == c.ws)
                    {
                        return Err(ApiError::not_found(Noun::Skill.missing()).into());
                    }
                    let effective_remote_url: Option<&str> = match &patch.remote_url {
                        Some(opt) => opt.as_deref(),
                        None => cur
                            .remote_url
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty()),
                    };
                    if check_remote_dup
                        && let Some(url) = effective_remote_url
                        && steve_store::projects::active_remote_owner(tx, &c.ws, url, Some(&id))?
                            .is_some()
                    {
                        return Err(already_remote().into());
                    }

                    let mut archive_remote_dirs: Vec<(String, String)> = Vec::new();
                    if restoring {
                        let live_visible_ids: HashSet<String> =
                            steve_store::node_directory::workspace_candidates(tx, &c.ws)?
                                .into_iter()
                                .map(|n| n.id)
                                .collect();
                        let live_bindings = steve_store::projects::bindings(tx, &c.ws, &id)?;
                        let mut live_expected_registered: BTreeMap<String, String> =
                            BTreeMap::new();
                        let mut stale_to_invalidate: Vec<(String, Option<String>)> = Vec::new();
                        for b in live_bindings {
                            if b.node_id.as_str() == "local"
                                || b.mode != ProjectNodeBindingMode::Directory
                                || b.status != ProjectNodeBindingStatus::Active
                            {
                                continue;
                            }
                            let Some(raw_path) = b.path.as_deref().filter(|p| p.starts_with('/'))
                            else {
                                continue;
                            };
                            let nid = b.node_id.as_str();
                            if live_visible_ids.contains(nid) {
                                check_remote_project_node_auth(tx, &c.ws, &c.me, nid)?;
                                live_expected_registered.insert(
                                    nid.to_owned(),
                                    raw_path.trim_end_matches('/').to_owned(),
                                );
                            } else {
                                stale_to_invalidate.push((
                                    nid.to_owned(),
                                    b.decision_id.map(|d| d.to_string()),
                                ));
                            }
                        }
                        if live_expected_registered != registered_map {
                            return Err(ApiError::Json(
                                409,
                                steve_i18n::t!("hub.project.state_changed"),
                            )
                            .into());
                        }
                        for (nid, dec_id) in stale_to_invalidate {
                            let _ = steve_store::projects::supersede_binding_decisions(
                                tx,
                                &c.ws,
                                &id,
                                &nid,
                                dec_id.as_deref(),
                                "restore_node_unavailable",
                                Some(&c.me),
                            )?;
                            let updated_binding = steve_store::projects::update_binding_access(
                                tx,
                                &steve_store::projects::UpdateProjectNodeBindingAccess {
                                    workspace_id: &c.ws,
                                    project_id: &id,
                                    node_id: &nid,
                                    status: ProjectNodeBindingStatus::Invalid,
                                    path: None,
                                    access_status: ProjectNodeAccessStatus::Denied,
                                    access_reason: Some(ProjectNodeAccessReason::InvalidTarget),
                                    access_detail: Some(
                                        "remote node was unavailable during project restore; re-verify binding",
                                    ),
                                    verified_at: None,
                                    next_check_at: None,
                                    decision_id: None,
                                },
                            )?;
                            if updated_binding.is_none() {
                                return Err(StoreError::Storage(
                                    "project_node_binding missing during restore invalidation"
                                        .into(),
                                )
                                .into());
                            }
                        }
                    } else if archiving {
                        archive_remote_dirs = steve_store::projects::bindings(tx, &c.ws, &id)?
                            .into_iter()
                            .filter(|b| {
                                b.node_id.as_str() != "local"
                                    && b.mode == ProjectNodeBindingMode::Directory
                                    && matches!(
                                        b.status,
                                        ProjectNodeBindingStatus::Active
                                            | ProjectNodeBindingStatus::Invalid
                                    )
                            })
                            .filter_map(|b| {
                                let path = b.path.filter(|p| p.starts_with('/'))?;
                                Some((b.node_id.to_string(), path))
                            })
                            .collect();
                    }

                    let updated = steve_store::projects::patch_in(tx, &id, &patch, &c.me)?;
                    if let Some((audit_action, detail)) = default_branch_audit {
                        tx.audit(&c.ws, &c.me, audit_action, &id, &detail)?;
                    }
                    if let Some((audit_action, detail)) = release_audit {
                        tx.audit(&c.ws, &c.me, audit_action, &id, &detail)?;
                    }
                    if let Some(detail) = review_detail {
                        tx.audit(&c.ws, &c.me, "project.review_config.update", &id, &detail)?;
                    }
                    let should_refresh_local = (archiving || restoring) && has_local_now;
                    Ok((updated, archive_remote_dirs, should_refresh_local))
                });
            let (updated, archive_remote_dirs, should_refresh_local) = out.map_err(ApiError::from)?;
            let body =
                serde_json::to_value(updated).map_err(|e| ApiError::internal(e.to_string()))?;
            Ok((body, archive_remote_dirs, should_refresh_local))
        })
        .await;
    let (body, archive_remote_dirs, should_refresh_local) = match patch_res {
        Ok(res) => res,
        Err(e) => {
            for (n, nid, rp) in registered_for_restore {
                compensate_unregister_root(&st, &n, &nid, &rp).await;
            }
            return Err(e);
        }
    };
    if let Some(action) = release_action {
        record_release_config_metric(action, "ok");
    }
    if should_refresh_local {
        refresh_local_roots(&st).await;
    }
    if archiving && !archive_remote_dirs.is_empty() {
        let access = crate::wire::project_access::ProjectAccessService::from_state(&st);
        for (node_id, path) in archive_remote_dirs {
            access
                .best_effort_remote_unregister_root(&actor, &node_id, &path)
                .await;
        }
    }
    ok(body)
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
    let mut visible_ids: HashSet<String> = dispatch_nodes.nodes.into_iter().map(|n| n.id).collect();
    visible_ids.insert("local".to_owned());

    let store = st.backend.0.clone();
    let project_id = id.clone();
    let actor = c.me.clone();
    let (removed, removed_remote_dirs) = super::blocking(
        move || -> Result<(Vec<String>, Vec<(String, String)>), ApiError> {
            let out: Result<_, BindingWriteError> = store.write(|tx| {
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
                let removed_remote_dirs: Vec<(String, String)> =
                    steve_store::projects::bindings(tx, &c.ws, &id)?
                        .into_iter()
                        .filter(|b| {
                            b.node_id.as_str() != "local"
                                && !visible_ids.contains(b.node_id.as_str())
                                && b.mode == ProjectNodeBindingMode::Directory
                                && b.status != ProjectNodeBindingStatus::Proposed
                        })
                        .filter_map(|b| {
                            let path = b.path.filter(|p| p.starts_with('/'))?;
                            Some((b.node_id.to_string(), path))
                        })
                        .collect();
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
                Ok((removed, removed_remote_dirs))
            });
            out.map_err(Into::into)
        },
    )
    .await?;

    if !removed_remote_dirs.is_empty() {
        let access = crate::wire::project_access::ProjectAccessService::from_state(st);
        for (node_id, path) in removed_remote_dirs {
            access
                .best_effort_remote_unregister_root(&actor, &node_id, &path)
                .await;
        }
    }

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
