//! Preview and provision a project directory on the target Node (colocated local Node or an
//! authorized paired remote Node) via `steve-node-api` RPCs. The Hub never touches host
//! filesystems or runs `git clone` directly.

use std::convert::Infallible;
use std::time::Duration;

use axum::response::{
    IntoResponse, Sse,
    sse::{Event, KeepAlive},
};
use axum::{Extension, body::Bytes, extract::State};
use serde_json::{Value, json};
use steve_node_api as na;
use tokio::sync::mpsc;

use super::projects::{
    Registration, SaveProjectTarget, TargetNode, already_project, already_remote,
    compensate_unregister_root, offline, recheck_project_node_auth, record_project_register_metric,
    resolve_project_node, validate_project_remote_url,
};
use super::{ApiResult, AppState, Ctx, check_len, json_body, ok};
use crate::error::ApiError;

/// How often the Hub polls the target Node for `git clone` progress while streaming SSE.
const SETUP_POLL_INTERVAL: Duration = Duration::from_millis(150);
/// Maximum accepted length (bytes) of the setup parent path field.
const MAX_PARENT_LEN: usize = 4096;
/// Maximum accepted length (bytes) of the setup directory name field.
const MAX_DIRECTORY_LEN: usize = 255;
/// Maximum accepted length (bytes) of the previewed destination path field.
const MAX_PREVIEW_LEN: usize = 8192;
/// Command acceptance deadline (ms) for `host.project_setup_start`.
const SETUP_COMMAND_TTL_MS: i64 = 60_000;
/// Bounded SSE event channel buffer for streaming setup progress.
const SETUP_SSE_BUFFER: usize = 32;

#[derive(serde::Deserialize)]
struct PreviewBody {
    parent: String,
    directory: String,
    node: Option<String>,
}

#[derive(serde::Deserialize)]
struct SetupBody {
    #[serde(flatten)]
    registration: Registration,
    node: Option<String>,
    parent: String,
    directory: String,
    preview: String,
    mode: String,
    remote: Option<String>,
    branch: Option<String>,
}

fn setup_error(e: na::ProjectSetupError) -> ApiError {
    use na::ProjectSetupError::*;
    let (code, msg) = match e {
        DirectoryName => (400, steve_i18n::t!("hub.project.setup_name")),
        Parent => (400, steve_i18n::t!("hub.project.setup_parent")),
        Conflict => (409, steve_i18n::t!("hub.project.setup_conflict")),
        Filesystem => (500, steve_i18n::t!("hub.project.setup_filesystem")),
        Remote => (400, steve_i18n::t!("hub.project.setup_remote")),
        Branch => (400, steve_i18n::t!("hub.project.setup_branch")),
        DefaultBranch => (400, steve_i18n::t!("hub.project.setup_default_branch")),
        Git => (503, steve_i18n::t!("hub.project.setup_git")),
        Authentication => (400, steve_i18n::t!("hub.project.setup_auth")),
        Network => (502, steve_i18n::t!("hub.project.setup_network")),
        Timeout => (504, steve_i18n::t!("hub.project.setup_timeout")),
        Clone => (400, steve_i18n::t!("hub.project.setup_clone")),
    };
    ApiError::Json(code, msg)
}

fn node_rpc_error(e: na::Error) -> ApiError {
    if e.reason
        .as_ref()
        .is_some_and(|r| r.is(na::NodeReason::LocalNodeUpdating))
    {
        return ApiError::Json(503, steve_i18n::t!("hub.node.local_updating"));
    }
    match e.code {
        na::Code::Unavailable => offline(),
        na::Code::Forbidden => ApiError::Json(403, e.safe_detail),
        na::Code::Busy => ApiError::Json(503, steve_i18n::t!("hub.project.setup_busy")),
        na::Code::Conflict => {
            ApiError::Json(409, steve_i18n::t!("hub.project.setup_preview_changed"))
        }
        na::Code::Invalid => ApiError::bad_request(e.safe_detail),
        _ => ApiError::internal(e.safe_detail),
    }
}

async fn setup_target(
    st: &AppState,
    c: &Ctx,
    target_node: &TargetNode,
    parent: String,
    directory: String,
) -> Result<String, ApiError> {
    let preview = target_node
        .node
        .project_setup_preview(na::ProjectSetupPreviewRequest { parent, directory })
        .await
        .map_err(node_rpc_error)?;
    let target = match preview {
        na::ProjectSetupPreview::Ready { path } => path,
        na::ProjectSetupPreview::Failed { error } => return Err(setup_error(error)),
    };
    let (lookup, node_id, ws) = (target.clone(), target_node.node_id.clone(), c.ws.clone());
    if st
        .read(move |r| {
            Ok(r.project_node_path_owner(&ws, &node_id, &lookup, None)?
                .is_some())
        })
        .await?
    {
        return Err(already_project());
    }
    Ok(target)
}

pub async fn setup_preview(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    let req: PreviewBody = json_body(&b)?;
    let mut bad = Vec::new();
    if !check_len(&req.parent, 1, MAX_PARENT_LEN) {
        bad.push("parent".into());
    }
    if !check_len(&req.directory, 1, MAX_DIRECTORY_LEN) {
        bad.push("directory".into());
    }
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }
    let target_node = resolve_project_node(&st, &c, req.node.as_deref(), true).await?;
    let path = setup_target(&st, &c, &target_node, req.parent, req.directory).await?;
    ok(json!({ "path": path }))
}

pub async fn setup(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    let req: SetupBody = json_body(&b)?;
    let mut bad = Vec::new();
    req.registration.check(&mut bad);
    if !check_len(&req.parent, 1, MAX_PARENT_LEN) {
        bad.push("parent".into());
    }
    if !check_len(&req.directory, 1, MAX_DIRECTORY_LEN) {
        bad.push("directory".into());
    }
    if !check_len(&req.preview, 1, MAX_PREVIEW_LEN) {
        bad.push("preview".into());
    }
    if req
        .remote
        .as_deref()
        .is_some_and(|r| !check_len(r, 1, na::MAX_GIT_REMOTE_LEN))
    {
        bad.push("remote".into());
    }
    if req
        .branch
        .as_deref()
        .is_some_and(|br| !check_len(br, 0, na::MAX_GIT_BRANCH_LEN))
    {
        bad.push("branch".into());
    }
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }
    let SetupBody {
        registration,
        node: node_arg,
        parent,
        directory,
        preview,
        mode,
        remote,
        branch,
    } = req;
    let branch = branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(str::to_owned);
    let remote = remote
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(str::to_owned);
    let target_node = resolve_project_node(&st, &c, node_arg.as_deref(), true).await?;
    let setup_mode = match (mode.as_str(), remote.clone(), branch.clone()) {
        ("empty", None, None) => na::ProjectSetupMode::Empty,
        ("clone", Some(remote), branch) => {
            let remote = validate_project_remote_url(&remote)?;
            if let Some(br) = branch.as_deref()
                && na::validate_git_branch(br).is_err()
            {
                return Err(setup_error(na::ProjectSetupError::Branch));
            }
            na::ProjectSetupMode::Clone { remote, branch }
        }
        _ => {
            return Err(ApiError::Invalid(vec![
                "mode".into(),
                "remote".into(),
                "branch".into(),
            ]));
        }
    };
    let git = matches!(setup_mode, na::ProjectSetupMode::Clone { .. });
    registration.validate(&st, &c).await?;
    if let Some(url) = remote.clone() {
        let ws = c.ws.clone();
        if st
            .read(move |r| Ok(r.project_active_remote_owner(&ws, &url, None)?.is_some()))
            .await?
        {
            return Err(already_remote());
        }
    }
    let target = setup_target(&st, &c, &target_node, parent.clone(), directory.clone()).await?;
    if target != preview {
        return Err(ApiError::Json(
            409,
            steve_i18n::t!("hub.project.setup_preview_changed"),
        ));
    }

    let now = steve_store::now();
    let op = na::OperationId::new(format!("op_setup_{}", uuid::Uuid::new_v4().simple()))
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let cmd = na::Command {
        id: op.clone(),
        issued_at: na::Timestamp(now),
        accept_before: na::Timestamp(now + SETUP_COMMAND_TTL_MS),
        grant: na::GrantId::new("hub").expect("constant grant"),
        body: na::ProjectSetupRequest {
            parent,
            directory,
            preview,
            mode: setup_mode,
        },
    };
    let initial = target_node
        .node
        .project_setup_start(cmd)
        .await
        .map_err(node_rpc_error)?;

    // A lost client connection isn't a rollback signal. In particular it must not interrupt the
    // transition from a complete directory to a registered project.
    let (tx, rx) = mpsc::channel::<Value>(SETUP_SSE_BUFFER);
    tokio::spawn(steve_i18n::bind(async move {
        let scope = if target_node.is_remote {
            "remote"
        } else {
            "local"
        };
        let mut status = initial;
        let mut last_event: Option<(String, Option<u8>)> = None;
        let final_result: Result<String, ApiError> = loop {
            if status.is_terminal() {
                if status.phase == "done" {
                    break Ok(status.path.unwrap_or(target));
                }
                let err = status
                    .error
                    .map(setup_error)
                    .unwrap_or_else(|| ApiError::internal("project setup failed"));
                break Err(err);
            }
            if git {
                let key = (status.phase.clone(), status.percent);
                if last_event.as_ref() != Some(&key) {
                    last_event = Some(key);
                    let mut ev = json!({ "phase": status.phase });
                    if let Some(pct) = status.percent {
                        ev["percent"] = json!(pct);
                    }
                    let _ = tx.try_send(ev);
                }
            }
            tokio::time::sleep(SETUP_POLL_INTERVAL).await;
            match target_node.node.project_setup_status(op.clone()).await {
                Ok(next) => status = next,
                Err(e) => break Err(node_rpc_error(e)),
            }
        };
        let result = match final_result {
            Err(e) => {
                record_project_register_metric(scope, false);
                json!({ "error": e.to_string() })
            }
            Ok(resolved) => {
                if git {
                    let _ = tx.try_send(json!({ "phase": "registering" }));
                }
                let registered = match recheck_project_node_auth(&st, &c, &target_node).await {
                    Err(e) => Err(e),
                    Ok(()) if target_node.is_remote => match target_node
                        .node
                        .register_root(na::RegisterRootRequest {
                            path: resolved.clone(),
                            display: String::new(),
                        })
                        .await
                        .map_err(node_rpc_error)
                    {
                        Ok(reg) => {
                            let canonical = reg.canonical_path.trim_end_matches('/').to_owned();
                            if na::host_root_id(&canonical).is_none() {
                                if !canonical.is_empty() {
                                    compensate_unregister_root(
                                        &st,
                                        &target_node.node,
                                        &target_node.node_id,
                                        &canonical,
                                    )
                                    .await;
                                }
                                Err(ApiError::bad_request(steve_i18n::t!(
                                    "hub.project.binding_invalid_path"
                                )))
                            } else {
                                Ok((canonical, true))
                            }
                        }
                        Err(e) => Err(e),
                    },
                    Ok(()) => Ok((resolved.trim_end_matches('/').to_owned(), false)),
                };
                match registered {
                    Err(e) => {
                        record_project_register_metric(scope, false);
                        json!({ "error": e.to_string() })
                    }
                    Ok((final_path, registered_remote)) => {
                        let save_res = registration
                            .save(
                                &st,
                                c,
                                SaveProjectTarget {
                                    device_id: target_node.device_id.clone(),
                                    node_id: Some(target_node.node_id.clone()),
                                    path: final_path.clone(),
                                    git,
                                    remote_url: remote,
                                    default_branch: branch,
                                },
                            )
                            .await;
                        match save_res {
                            Ok(project) => {
                                if !target_node.is_remote
                                    && let Some(ws) = st.workspaces.clone()
                                {
                                    let _ = super::blocking(move || Ok(ws.refresh_roots())).await;
                                }
                                record_project_register_metric(scope, true);
                                json!({ "project": project })
                            }
                            Err(err) => {
                                if target_node.is_remote && registered_remote {
                                    compensate_unregister_root(
                                        &st,
                                        &target_node.node,
                                        &target_node.node_id,
                                        &final_path,
                                    )
                                    .await;
                                }
                                record_project_register_metric(scope, false);
                                let error_msg = match err {
                                    ApiError::Json(code, msg) if (400..500).contains(&code) => msg,
                                    other => {
                                        tracing::warn!(
                                            node = %target_node.node_id,
                                            error = %other,
                                            "project setup DB registration failed"
                                        );
                                        steve_i18n::t!("hub.project.setup_registration")
                                    }
                                };
                                json!({ "error": error_msg })
                            }
                        }
                    }
                }
            }
        };
        let _ = tx.send(result).await;
    }));
    let events = futures::stream::unfold(rx, |mut rx| async move {
        let value = rx.recv().await?;
        Some((
            Ok::<_, Infallible>(Event::default().data(value.to_string())),
            rx,
        ))
    });
    Ok((
        [("x-accel-buffering", "no")],
        Sse::new(events).keep_alive(KeepAlive::default()),
    )
        .into_response())
}

/// Routes mounted behind the shared API login and body-limit layers.
pub(crate) fn routes() -> axum::Router<super::AppState> {
    use super::*;
    Router::new()
        .route(
            "/projects/setup/preview",
            post(project_setup::setup_preview),
        )
        .route("/projects/setup", post(project_setup::setup))
}
