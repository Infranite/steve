//! Preview and provision a project directory on the target Node (Hub or remote) via
//! `steve-node-api` RPCs, or register a portable Git repository directly without an initial clone.
//! The Hub never touches project directories on disk or runs `git clone` directly.

use std::convert::Infallible;
use std::time::Duration;

use axum::response::{
    IntoResponse, Sse,
    sse::{Event, KeepAlive},
};
use axum::{Extension, body::Bytes, extract::State};
use futures::stream;
use serde_json::{Value, json};
use steve_node_api as na;
use tokio::sync::mpsc;

use super::projects::{
    Registration, already_project, maybe_revoke_remote_root, offline, record_register_metric,
    remote_exists, require_fs_owner, resolve_project_node,
};
use super::{ApiResult, AppState, Ctx, check_len, json_body, ok};
use crate::error::ApiError;

/// How often the Hub polls the target Node for `git clone` progress while streaming SSE.
const SETUP_POLL_INTERVAL: Duration = Duration::from_millis(150);

#[derive(serde::Deserialize)]
struct PreviewBody {
    parent: String,
    directory: String,
    #[serde(default)]
    node: Option<String>,
}

#[derive(serde::Deserialize)]
struct SetupBody {
    #[serde(flatten)]
    registration: Registration,
    #[serde(default)]
    node: Option<String>,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    directory: Option<String>,
    #[serde(default)]
    preview: Option<String>,
    mode: String,
    #[serde(default)]
    remote: Option<String>,
    #[serde(default)]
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
    node: &dyn na::Node,
    device_id: &str,
    parent: String,
    directory: String,
) -> Result<String, ApiError> {
    let preview = node
        .project_setup_preview(na::ProjectSetupPreviewRequest { parent, directory })
        .await
        .map_err(node_rpc_error)?;
    let target = match preview {
        na::ProjectSetupPreview::Ready { path } => path,
        na::ProjectSetupPreview::Failed { error } => return Err(setup_error(error)),
    };
    let (lookup, dev, ws) = (target.clone(), device_id.to_string(), c.ws.clone());
    if st
        .read(move |r| Ok(r.project_by_device_path(&ws, &dev, &lookup)?.is_some()))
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
    require_fs_owner(&c)?;
    let req: PreviewBody = json_body(&b)?;
    let mut bad = Vec::new();
    if !check_len(&req.parent, 1, 4096) {
        bad.push("parent".into());
    }
    if !check_len(&req.directory, 1, 255) {
        bad.push("directory".into());
    }
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }
    let target = resolve_project_node(&st, &c, req.node.as_deref()).await?;
    let path = setup_target(
        &st,
        &c,
        target.node.as_ref(),
        &target.device_id,
        req.parent,
        req.directory,
    )
    .await?;
    ok(json!({ "path": path }))
}

pub async fn setup(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    require_fs_owner(&c)?;
    let req: SetupBody = json_body(&b)?;
    let mut bad = Vec::new();
    req.registration.check(&mut bad);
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
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty());
    let node_trimmed = node_arg.as_deref().map(str::trim);
    let portable_no_node =
        mode == "clone" && matches!(node_trimmed, None | Some("") | Some("none"));

    if !portable_no_node {
        if node_trimmed == Some("none") {
            bad.push("node".into());
        }
        if !parent.as_deref().is_some_and(|p| check_len(p, 1, 4096)) {
            bad.push("parent".into());
        }
        if !directory.as_deref().is_some_and(|d| check_len(d, 1, 255)) {
            bad.push("directory".into());
        }
        if !preview.as_deref().is_some_and(|p| check_len(p, 1, 8192)) {
            bad.push("preview".into());
        }
    }
    if remote.as_deref().is_some_and(|r| !check_len(r, 1, 4096)) {
        bad.push("remote".into());
    }
    if branch.as_deref().is_some_and(|br| !check_len(br, 1, 255)) {
        bad.push("branch".into());
    }
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }

    let (git, canonical_remote, validated_branch) = match (mode.as_str(), remote) {
        ("empty", None) if branch.is_none() => (false, None, None),
        ("clone", Some(raw_remote)) => {
            let valid_remote =
                na::validate_git_remote(&raw_remote, steve_modules::net::forbid_real_hosts())
                    .map_err(setup_error)?;
            let valid_branch = branch
                .map(|b| na::validate_git_branch(&b))
                .transpose()
                .map_err(setup_error)?;
            let (ws, lookup) = (c.ws.clone(), valid_remote.clone());
            if st
                .read(move |r| Ok(r.project_by_remote(&ws, &lookup)?.is_some()))
                .await?
            {
                return Err(remote_exists());
            }
            (true, Some(valid_remote), valid_branch)
        }
        _ => {
            return Err(ApiError::Invalid(vec![
                "mode".into(),
                "remote".into(),
                "branch".into(),
            ]));
        }
    };

    registration.validate(&st, &c).await?;

    if portable_no_node {
        let project = match registration
            .save(
                &st,
                c,
                String::new(),
                String::new(),
                true,
                canonical_remote,
                validated_branch,
            )
            .await
        {
            Ok(p) => {
                record_register_metric("clone", "portable", "ok");
                p
            }
            Err(e) => {
                record_register_metric("clone", "portable", "registration_failed");
                return Err(e);
            }
        };
        let events = stream::once(async move {
            Ok::<_, Infallible>(Event::default().data(json!({ "project": project }).to_string()))
        });
        return Ok((
            [("x-accel-buffering", "no")],
            Sse::new(events).keep_alive(KeepAlive::default()),
        )
            .into_response());
    }

    let parent = parent.expect("validated above");
    let directory = directory.expect("validated above");
    let preview = preview.expect("validated above");
    let target_label_early = match node_trimmed {
        None | Some("") | Some("hub") | Some("local") => "hub",
        _ => "remote",
    };
    let mode_label = if git { "clone" } else { "empty" };
    let target = match resolve_project_node(&st, &c, node_arg.as_deref()).await {
        Ok(t) => t,
        Err(e) => {
            record_register_metric(mode_label, target_label_early, "node_unavailable");
            return Err(e);
        }
    };
    let target_label = if target.is_local { "hub" } else { "remote" };
    let resolved_target = match setup_target(
        &st,
        &c,
        target.node.as_ref(),
        &target.device_id,
        parent.clone(),
        directory.clone(),
    )
    .await
    {
        Ok(t) => t,
        Err(e) => {
            record_register_metric(mode_label, target_label, "setup_failed");
            return Err(e);
        }
    };
    if resolved_target != preview {
        record_register_metric(mode_label, target_label, "preview_changed");
        return Err(ApiError::Json(
            409,
            steve_i18n::t!("hub.project.setup_preview_changed"),
        ));
    }

    let setup_mode = match canonical_remote.clone() {
        Some(remote) => na::ProjectSetupMode::Clone {
            remote,
            branch: validated_branch.clone(),
        },
        None => na::ProjectSetupMode::Empty,
    };
    let now = steve_store::now();
    let op = na::OperationId::new(format!("op_setup_{}", uuid::Uuid::new_v4().simple()))
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let cmd = na::Command {
        id: op.clone(),
        issued_at: na::Timestamp(now),
        accept_before: na::Timestamp(now + 60_000),
        grant: na::GrantId::new("hub").expect("constant grant"),
        body: na::ProjectSetupRequest {
            parent,
            directory,
            preview,
            mode: setup_mode,
        },
    };
    let initial = match target.node.project_setup_start(cmd).await {
        Ok(st_init) => st_init,
        Err(e) => {
            record_register_metric(mode_label, target_label, "setup_failed");
            return Err(node_rpc_error(e));
        }
    };

    // A lost client connection isn't a rollback signal. In particular it must not interrupt the
    // transition from a complete directory to a registered project.
    let (tx, rx) = mpsc::channel::<Value>(32);
    tokio::spawn(steve_i18n::bind(async move {
        let mut status = initial;
        let mut last_event: Option<(String, Option<u8>)> = None;
        let final_result: Result<String, ApiError> = loop {
            if status.is_terminal() {
                if status.phase == "done" {
                    break Ok(status.path.unwrap_or(resolved_target));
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
            match target.node.project_setup_status(op.clone()).await {
                Ok(next) => status = next,
                Err(e) => break Err(node_rpc_error(e)),
            }
        };
        let result = match final_result {
            Err(e) => {
                record_register_metric(mode_label, target_label, "setup_failed");
                json!({ "error": e.to_string() })
            }
            Ok(resolved) => {
                if git {
                    let _ = tx.try_send(json!({ "phase": "registering" }));
                }
                let registered_path = if target.is_local {
                    Ok(resolved)
                } else {
                    target
                        .node
                        .register_root(na::RegisterRootRequest {
                            path: resolved,
                            display: registration.name.clone(),
                        })
                        .await
                        .map(|r| r.canonical_path)
                        .map_err(node_rpc_error)
                };
                match registered_path {
                    Ok(final_path) => {
                        let dev_for_revoke = target.device_id.clone();
                        let path_for_revoke = final_path.clone();
                        match registration
                            .save(
                                &st,
                                c,
                                target.device_id,
                                final_path,
                                git,
                                canonical_remote,
                                validated_branch,
                            )
                            .await
                        {
                            Ok(project) => {
                                record_register_metric(mode_label, target_label, "ok");
                                json!({ "project": project })
                            }
                            Err(_) => {
                                if !target.is_local {
                                    maybe_revoke_remote_root(
                                        &st,
                                        &dev_for_revoke,
                                        &path_for_revoke,
                                        "rollback",
                                    )
                                    .await;
                                }
                                record_register_metric(
                                    mode_label,
                                    target_label,
                                    "registration_failed",
                                );
                                json!({ "error": steve_i18n::t!("hub.project.setup_registration") })
                            }
                        }
                    }
                    Err(_) => {
                        record_register_metric(
                            mode_label,
                            target_label,
                            "root_registration_failed",
                        );
                        json!({ "error": steve_i18n::t!("hub.project.setup_registration") })
                    }
                }
            }
        };
        let _ = tx.send(result).await;
    }));
    let events = stream::unfold(rx, |mut rx| async move {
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
