//! `/api/projects*` and `/api/fs/browse`.
//!
//! Host directory browsing, existence checks, git detection, README reads, and remote project
//! root registration go through `steve-node-api` over the target Node (`hub` or a paired remote
//! Node with execution permitted); the Hub never touches project directories on disk.

use std::collections::HashMap;
use std::path::Path as FsPath;
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use serde_json::{Value, json};
use steve_node_api as na;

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

pub(super) struct ProjectNodeTarget {
    pub(super) device_id: String,
    pub(super) node: Arc<dyn na::Node>,
    pub(super) is_local: bool,
}

pub(super) async fn resolve_project_node(
    st: &AppState,
    c: &Ctx,
    requested: Option<&str>,
) -> Result<ProjectNodeTarget, ApiError> {
    let trimmed = requested.map(str::trim).filter(|s| !s.is_empty());
    match trimmed {
        None | Some("hub") | Some("local") => {
            return Ok(ProjectNodeTarget {
                device_id: "hub".into(),
                node: local_node(st)?,
                is_local: true,
            });
        }
        Some(_) => {}
    }
    let raw = trimmed.expect("non-empty remote node id");
    let node_id = na::NodeId::new(raw.to_string())
        .map_err(|_| ApiError::Json(404, steve_i18n::t!("hub.project.node_not_found")))?;
    let svc = st
        .nodes
        .as_ref()
        .ok_or_else(|| ApiError::Json(404, steve_i18n::t!("hub.project.node_not_found")))?
        .clone();
    enum Admission {
        Local,
        RemoteOk,
        NotFound,
        Paused,
        Forbidden(String),
    }
    let store = svc.store.clone();
    let nid = node_id.to_string();
    let ws = c.ws.clone();
    let me = c.me.clone();
    let admission = tokio::task::spawn_blocking(move || {
        store.read(|r| {
            let Some(row) = steve_store::nodes::get(r, &nid)? else {
                return Ok::<_, steve_store::StoreError>(Admission::NotFound);
            };
            if row.local {
                return Ok(Admission::Local);
            }
            if row.owner != me || matches!(row.state.as_str(), "pending" | "revoked") {
                return Ok(Admission::NotFound);
            }
            if row.state == "paused" {
                return Ok(Admission::Paused);
            }
            match crate::wire::node_binding::remote_refusal(r, &nid, &ws)? {
                Some(why) => Ok(Admission::Forbidden(why.why())),
                None => Ok(Admission::RemoteOk),
            }
        })
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(|e| ApiError::internal(e.to_string()))?;

    match admission {
        Admission::Local => {
            return Ok(ProjectNodeTarget {
                device_id: "hub".into(),
                node: local_node(st)?,
                is_local: true,
            });
        }
        Admission::NotFound => {
            return Err(ApiError::Json(
                404,
                steve_i18n::t!("hub.project.node_not_found"),
            ));
        }
        Admission::Paused => {
            return Err(ApiError::Json(
                403,
                steve_i18n::t!("hub.project.node_paused"),
            ));
        }
        Admission::Forbidden(msg) => return Err(ApiError::Json(403, msg)),
        Admission::RemoteOk => {}
    }

    let Some(conn) = svc.registry.conn(node_id.as_str()) else {
        return Err(ApiError::Json(
            503,
            steve_i18n::t!("hub.project.node_offline"),
        ));
    };
    if conn.is_upgrade() {
        return Err(ApiError::Json(
            409,
            steve_i18n::t!("hub.project.node_upgrade_required"),
        ));
    }
    let remote = svc.fleet.remote(&node_id);
    let caps = {
        use na::Discovery as _;
        match remote.cached_capabilities() {
            Some(c) => c,
            None => remote.probe(false).await.map_err(map_node_err)?,
        }
    };
    if !caps.supports_project_ops() {
        if caps.capacity.execs > 0 {
            return Err(ApiError::Json(
                409,
                steve_i18n::t!("hub.project.node_upgrade_required"),
            ));
        }
        return Err(ApiError::Json(
            403,
            steve_i18n::t!("hub.project.node_exec_disabled"),
        ));
    }
    Ok(ProjectNodeTarget {
        device_id: node_id.to_string(),
        node: remote,
        is_local: false,
    })
}

pub(super) fn map_node_err(e: na::Error) -> ApiError {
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
    pub(super) name: String,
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
        device_id: String,
        path: String,
        git: bool,
        remote_url: Option<String>,
        default_branch: Option<String>,
    ) -> Result<Value, ApiError> {
        let Self {
            name,
            description,
            worktree,
            default_bot,
        } = self;
        st.write(move |r| {
            if let Some(ref remote) = remote_url
                && r.project_by_remote(&c.ws, remote)?.is_some()
            {
                return Err(remote_exists());
            }
            if !path.is_empty()
                && r.project_by_device_path(&c.ws, &device_id, &path)?
                    .is_some()
            {
                return Err(already_project());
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
                    default_branch: default_branch.clone(),
                },
            )?;
            let id = x.get("id").and_then(Value::as_str).unwrap_or_default();
            r.audit(
                &c.me,
                "project.create",
                id,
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

pub(super) fn remote_exists() -> ApiError {
    ApiError::Json(409, steve_i18n::t!("hub.project.remote_exists"))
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
    #[serde(default)]
    node: Option<String>,
}

pub(super) fn record_register_metric(
    mode: &'static str,
    target: &'static str,
    outcome: &'static str,
) {
    metrics::counter!(
        "steve_project_register_total",
        "mode" => mode,
        "target" => target,
        "outcome" => outcome
    )
    .increment(1);
}

fn resolve_checked_dir_path(
    target: &ProjectNodeTarget,
    resolved_path: String,
    raw: &str,
) -> Result<String, ApiError> {
    if !resolved_path.is_empty() {
        return Ok(resolved_path);
    }
    if target.is_local {
        return Ok(expand(raw));
    }
    Err(ApiError::internal(
        "remote node did not return a resolved directory path",
    ))
}

pub(super) async fn maybe_revoke_remote_root(
    st: &AppState,
    device_id: &str,
    path: &str,
    reason: &'static str,
) {
    if device_id.is_empty() || device_id == "hub" || path.is_empty() {
        return;
    }
    let dev_owned = device_id.to_owned();
    let path_owned = path.to_owned();
    let active = match st
        .read(move |r| Ok(r.project_active_count_by_device_path(&dev_owned, &path_owned)?))
        .await
    {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!(node = %device_id, reason, "count active projects for root failed: {e}");
            metrics::counter!(
                "steve_project_root_revoke_total",
                "reason" => reason,
                "outcome" => "error"
            )
            .increment(1);
            return;
        }
    };
    if active > 0 {
        metrics::counter!(
            "steve_project_root_revoke_total",
            "reason" => reason,
            "outcome" => "skipped_in_use"
        )
        .increment(1);
        return;
    }
    let Some(svc) = st.nodes.as_ref() else {
        metrics::counter!(
            "steve_project_root_revoke_total",
            "reason" => reason,
            "outcome" => "offline"
        )
        .increment(1);
        return;
    };
    let Ok(node_id) = na::NodeId::new(device_id) else {
        return;
    };
    if svc.registry.conn(node_id.as_str()).is_none() {
        metrics::counter!(
            "steve_project_root_revoke_total",
            "reason" => reason,
            "outcome" => "offline"
        )
        .increment(1);
        return;
    }
    use na::WorkspaceExecutor as _;
    match svc
        .fleet
        .remote(&node_id)
        .unregister_root(na::UnregisterRootRequest {
            path: path.to_owned(),
        })
        .await
    {
        Ok(_) => {
            metrics::counter!(
                "steve_project_root_revoke_total",
                "reason" => reason,
                "outcome" => "ok"
            )
            .increment(1);
        }
        Err(e) => {
            tracing::warn!(node = %device_id, reason, "best-effort unregister_root failed: {e}");
            metrics::counter!(
                "steve_project_root_revoke_total",
                "reason" => reason,
                "outcome" => "error"
            )
            .increment(1);
        }
    }
}

pub async fn create(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    if let Err(e) = require_fs_owner(&c) {
        record_register_metric("existing", "unknown", "forbidden");
        return Err(e);
    }
    let req: CreateBody = match json_body(&b) {
        Ok(r) => r,
        Err(e) => {
            record_register_metric("existing", "unknown", "invalid");
            return Err(e);
        }
    };
    let mut bad = Vec::new();
    req.registration.check(&mut bad);
    if req.path.is_empty() {
        bad.push("path".into());
    }
    if !bad.is_empty() {
        record_register_metric("existing", "unknown", "invalid");
        return Err(ApiError::Invalid(bad));
    }
    let CreateBody {
        registration,
        path: raw,
        node,
    } = req;
    let initial_target_label = if node
        .as_deref()
        .map(str::trim)
        .is_none_or(|s| s.is_empty() || s == "hub" || s == "local")
    {
        "hub"
    } else {
        "remote"
    };
    let target = match resolve_project_node(&st, &c, node.as_deref()).await {
        Ok(t) => t,
        Err(e) => {
            record_register_metric("existing", initial_target_label, "node_unavailable");
            return Err(e);
        }
    };
    let target_label = if target.is_local { "hub" } else { "remote" };
    if let Err(e) = registration.validate(&st, &c).await {
        record_register_metric("existing", target_label, "invalid");
        return Err(e);
    }
    let info = match target
        .node
        .describe_dir(na::DescribeDirRequest {
            path: raw.clone(),
            with_readme: false,
        })
        .await
    {
        Ok(info) => info,
        Err(e) => {
            record_register_metric("existing", target_label, "error");
            return Err(map_node_err(e));
        }
    };
    if !info.exists || !info.is_dir {
        record_register_metric("existing", target_label, "dir_missing");
        return Err(ApiError::bad_request(steve_i18n::t!(
            "hub.project.dir_missing",
            path = raw
        )));
    }
    let resolved = match resolve_checked_dir_path(&target, info.resolved_path, &raw) {
        Ok(p) => p,
        Err(e) => {
            record_register_metric("existing", target_label, "error");
            return Err(e);
        }
    };
    {
        let (ws, dev, lookup) = (c.ws.clone(), target.device_id.clone(), resolved.clone());
        match st
            .read(move |r| Ok(r.project_by_device_path(&ws, &dev, &lookup)?.is_some()))
            .await
        {
            Ok(true) => {
                record_register_metric("existing", target_label, "duplicate");
                return Err(already_project());
            }
            Ok(false) => {}
            Err(e) => {
                record_register_metric("existing", target_label, "error");
                return Err(e);
            }
        }
    }
    let path = if target.is_local {
        resolved
    } else {
        match target
            .node
            .register_root(na::RegisterRootRequest {
                path: resolved,
                display: registration.name.clone(),
            })
            .await
        {
            Ok(reg) => reg.canonical_path,
            Err(e) => {
                record_register_metric("existing", target_label, "root_registration_failed");
                return Err(map_node_err(e));
            }
        }
    };
    let device_for_revoke = target.device_id.clone();
    let path_for_revoke = path.clone();
    let saved = match registration
        .save(&st, c, target.device_id, path, info.git, None, None)
        .await
    {
        Ok(s) => s,
        Err(e) => {
            if !target.is_local {
                maybe_revoke_remote_root(&st, &device_for_revoke, &path_for_revoke, "rollback")
                    .await;
            }
            record_register_metric("existing", target_label, "registration_failed");
            return Err(e);
        }
    };
    record_register_metric("existing", target_label, "ok");
    ok(saved)
}

pub async fn patch_one(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    let (i, ws) = (id.clone(), c.ws.clone());
    let before = st
        .read(move |r| Ok(own(r.project_get(&i)?, &ws, Noun::Project)?))
        .await?;
    let before_archived = before
        .get("archived")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let before_device_id = before
        .get("device_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let before_path = before
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    let req: PatchBody = json_body(&b)?;
    let req_archived = req.archived;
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
    match req.release {
        Patch::Missing => {}
        Patch::Value(None) => {
            p.insert("release".into(), Value::Null);
        }
        Patch::Value(Some(v)) => match serde_json::from_value::<ReleaseIn>(v) {
            Ok(r) if r.kind == "script" && check_len(&r.cmd, 1, 2000) => {
                p.insert(
                    "release".into(),
                    json!(steve_store::Release {
                        kind: r.kind,
                        cmd: r.cmd,
                    }),
                );
            }
            _ => bad.push("release".into()),
        },
    }
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }
    let patched = st
        .write(move |r| {
            if let Some(Value::String(bot)) = p.get("default_bot")
                && !bot.is_empty()
            {
                own_bot(r, bot, &c.ws)?;
            }
            Ok(Value::Object(r.project_patch(&id, &p, &c.me)?))
        })
        .await?;
    if !before_archived
        && req_archived == Some(true)
        && !before_device_id.is_empty()
        && before_device_id != "hub"
        && !before_path.is_empty()
    {
        maybe_revoke_remote_root(&st, &before_device_id, &before_path, "archive").await;
    }
    ok(patched)
}

/// Let Steve draft a description from what is in the directory (read on the target Node).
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
    let target = resolve_project_node(&st, &c, req.node.as_deref()).await?;
    let raw = req.path;
    let missing = || ApiError::bad_request(steve_i18n::t!("hub.project.dir_missing", path = raw));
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
    let path = resolve_checked_dir_path(&target, info.resolved_path, &raw)?;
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

/// The directory chooser of a new project: delegated to the target Node (`browse_dir` RPC),
/// for the instance owner only.
pub async fn browse(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    require_fs_owner(&c)?;
    let target = resolve_project_node(&st, &c, q.get("node").map(String::as_str)).await?;
    let raw = q.get("path").cloned().unwrap_or_default();
    let resp = target
        .node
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
        .route("/fs/browse", get(projects::browse))
}
