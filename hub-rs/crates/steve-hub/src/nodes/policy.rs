//! Hub HTTP endpoints and live sync for remote Node execution policy management.
//!
//! Security boundary:
//! - Hub can submit host-confirmation proposals (`create_request`), cancel pending proposals
//!   (`cancel_request`), execute safe-direction tightening (`tighten`), revoke enrolled passkeys
//!   (`passkey_revoke`), and relay WebAuthn ceremonies (`relax_start`/`relax_finish` and
//!   `passkey_register_start`/`passkey_register_finish`).
//! - Hub NEVER possesses private passkey material and NEVER approves policy widening or passkey
//!   enrollments; the Node itself enforces direction checks, host-confirmed passkey enrollment,
//!   and cryptographic WebAuthn verification against `<STEVE_HOME>/node/policy/`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use steve_modules::Caller;
use steve_node_api::{
    Code, Discovery as _, NodeId, NodePolicyAuditEntry, NodePolicyChangeRequest,
    NodePolicyPasskeyRegisterFinishRequest, NodePolicyPasskeyRegisterStartRequest,
    NodePolicyPasskeyRevokeRequest, NodePolicyRelaxFinishRequest, NodePolicyRelaxStartRequest,
    NodePolicyState, NodePolicyTightenRequest,
};
use steve_node_wire::Conn;
use steve_store::{StoreError, UserRows};
use steve_types::devices::{
    CreateNodePolicyRequest, NodeMaintenanceLogEntry, NodeMaintenanceLogResponse,
    RegisterNodePasskeyFinishRequest, RegisterNodePasskeyStartRequest,
    RelaxNodePolicyFinishRequest, RelaxNodePolicyStartRequest, TightenNodePolicyRequest,
};

use super::{NodeService, now};
use crate::error::json_response;

const POLICY_RPC_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_MAINTENANCE_LOG_LIMIT: usize = 50;
const MAX_MAINTENANCE_LOG_LIMIT: usize = 200;

fn err(status: u16, msg: impl Into<String>) -> Response {
    json_response(status, &json!({ "error": msg.into() }))
}

fn no_store<T: serde::Serialize>(body: &T) -> Response {
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(body),
    )
        .into_response()
}

fn map_node_err(e: steve_node_api::Error) -> Response {
    let status = match e.code {
        Code::Unsupported => 501,
        Code::Conflict | Code::Stale => 409,
        Code::Forbidden => 403,
        Code::Exhausted => 429,
        Code::Invalid => 400,
        Code::NotFound => 404,
        Code::Timeout => 504,
        _ => 503,
    };
    let msg = if e.code == Code::Unsupported {
        "This Node version does not support this policy capability; update the Node or run `steve node policy` on that machine."
            .to_owned()
    } else {
        e.safe_detail
    };
    err(status, msg)
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, StoreError> + Send + 'static,
) -> Result<T, Box<Response>> {
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => {
            tracing::error!("nodes policy: {e}");
            Err(Box::new(err(500, "internal")))
        }
        Err(_) => Err(Box::new(err(500, "internal"))),
    }
}

async fn authorize_owner(
    svc: &Arc<NodeService>,
    id: &str,
    me: &str,
) -> Result<(NodeId, steve_store::nodes::NodeRow), Box<Response>> {
    let Ok(node_id) = NodeId::new(id) else {
        return Err(Box::new(err(404, "Node not found")));
    };
    let store = svc.store.clone();
    let id_owned = id.to_owned();
    let me_owned = me.to_owned();
    let row = blocking(move || store.read(|r| steve_store::nodes::get(r, &id_owned))).await?;
    let Some(row) = row else {
        return Err(Box::new(err(404, "Node not found")));
    };
    if row.local || row.owner != me_owned {
        return Err(Box::new(err(404, "Node not found")));
    }
    Ok((node_id, row))
}

async fn authorize_and_live_conn(
    svc: &Arc<NodeService>,
    id: &str,
    me: &str,
) -> Result<(NodeId, Arc<Conn>), Box<Response>> {
    let (node_id, row) = authorize_owner(svc, id, me).await?;
    if row.state == "revoked" {
        return Err(Box::new(err(409, "Node is revoked")));
    }
    let Some(conn) = svc
        .registry
        .conn(node_id.as_str())
        .filter(|c| !c.is_closed())
    else {
        return Err(Box::new(err(
            409,
            "Node is offline; reconnect it or run `steve node policy` on that machine.",
        )));
    };
    if conn.is_upgrade() {
        return Err(Box::new(err(
            409,
            "Node requires upgrade before managing policy from the Hub.",
        )));
    }
    Ok((node_id, conn))
}

fn parse_rp_url(raw: &str) -> Option<(String, String, String)> {
    let url = reqwest::Url::parse(raw.trim()).ok()?;
    let domain = url.domain()?.to_ascii_lowercase();
    if !(url.scheme() == "https" || (url.scheme() == "http" && domain == "localhost")) {
        return None;
    }
    let host = match url.port() {
        Some(p) => format!("{domain}:{p}"),
        None => domain.clone(),
    };
    let origin = url.origin().ascii_serialization();
    Some((host, domain, origin))
}

fn resolve_rp_origin(
    svc: &NodeService,
    headers: &HeaderMap,
) -> Result<(String, String), Box<Response>> {
    let urls = svc.public_urls.get().map(Vec::as_slice).unwrap_or(&[]);
    let rps: Vec<(String, String, String)> = urls.iter().filter_map(|u| parse_rp_url(u)).collect();
    if rps.is_empty() {
        return Err(Box::new(err(
            400,
            "This access URL cannot use passkeys (requires an HTTPS domain or localhost in STEVE_PUBLIC_URLS); use local host confirmation instead.",
        )));
    }
    let req_host = steve_modules::vault::webauthn::request_host(headers);
    let chosen = if req_host.is_empty() {
        &rps[0]
    } else {
        rps.iter()
            .find(|(host, _, _)| host == &req_host)
            .unwrap_or(&rps[0])
    };
    Ok((chosen.1.clone(), chosen.2.clone()))
}

async fn ingest_policy_audit(svc: &Arc<NodeService>, node_id: &NodeId, state: &NodePolicyState) {
    if state.recent_audit.is_empty() {
        return;
    }
    let store = svc.store.clone();
    let node_str = node_id.to_string();
    let entries = state.recent_audit.clone();
    if let Err(e) = tokio::task::spawn_blocking(move || {
        store.write(|tx| {
            for entry in entries.iter().rev() {
                steve_store::nodes::audit_policy_entry_if_absent(tx, &node_str, entry)?;
            }
            Ok::<_, StoreError>(())
        })
    })
    .await
    {
        tracing::warn!(node = %node_id, "ingesting policy audit: {e}");
    }
}

/// Refreshes Hub host info, cached capabilities, and harness caches after a Node policy change.
pub(super) async fn sync_node_policy(svc: Arc<NodeService>, node: NodeId, conn: Arc<Conn>) {
    svc.fleet.remote(&node).invalidate_capabilities();
    let learned = super::listener::learn_host(svc.clone(), node.clone(), conn)
        .await
        .is_some();
    if let Some(cb) = svc.policy_refresh.get() {
        cb(node.as_str());
    }
    super::tell(&svc.store, node.as_str()).await;
    metrics::counter!(
        "steve_hub_node_policy_sync_total",
        "learned" => if learned { "true" } else { "false" }
    )
    .increment(1);
}

async fn run_policy_rpc<F>(
    svc: Arc<NodeService>,
    id: String,
    caller: Caller,
    action: &'static str,
    hub_audit: Option<(&'static str, String)>,
    rpc: F,
) -> Response
where
    F: FnOnce(
        Arc<steve_node_wire::RemoteNode>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = steve_node_api::ApiResult<steve_node_api::NodePolicyState>,
                > + Send,
        >,
    >,
{
    let (node_id, conn) = match authorize_and_live_conn(&svc, &id, &caller.me).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    run_policy_rpc_with_conn(svc, node_id, conn, caller, action, hub_audit, rpc).await
}

async fn run_policy_rpc_with_conn<F>(
    svc: Arc<NodeService>,
    node_id: NodeId,
    conn: Arc<Conn>,
    caller: Caller,
    action: &'static str,
    hub_audit: Option<(&'static str, String)>,
    rpc: F,
) -> Response
where
    F: FnOnce(
        Arc<steve_node_wire::RemoteNode>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = steve_node_api::ApiResult<steve_node_api::NodePolicyState>,
                > + Send,
        >,
    >,
{
    let remote = svc.fleet.remote(&node_id);
    let res = match tokio::time::timeout(POLICY_RPC_TIMEOUT, rpc(remote)).await {
        Ok(r) => r,
        Err(_) => {
            metrics::counter!(
                "steve_hub_node_policy_requests_total",
                "action" => action,
                "outcome" => "timeout"
            )
            .increment(1);
            return err(504, "timed out waiting for Node policy response");
        }
    };
    match res {
        Ok(policy) => {
            if let Some((audit_what, audit_detail)) = hub_audit {
                let store = svc.store.clone();
                let node_str = node_id.to_string();
                let me = caller.me.clone();
                if let Err(e) = tokio::task::spawn_blocking(move || {
                    store.write(|tx| {
                        steve_store::nodes::audit(
                            tx,
                            Some(&node_str),
                            Some(&me),
                            audit_what,
                            Some(&audit_detail),
                            now(),
                        )
                    })
                })
                .await
                {
                    tracing::warn!(node = %node_id, "auditing {audit_what}: {e}");
                }
            }
            ingest_policy_audit(&svc, &node_id, &policy).await;
            metrics::counter!(
                "steve_hub_node_policy_requests_total",
                "action" => action,
                "outcome" => "ok"
            )
            .increment(1);
            sync_node_policy(svc, node_id, conn).await;
            json_response(200, &json!({ "policy": policy }))
        }
        Err(e) => {
            metrics::counter!(
                "steve_hub_node_policy_requests_total",
                "action" => action,
                "outcome" => "error"
            )
            .increment(1);
            map_node_err(e)
        }
    }
}

/// `POST /api/nodes/{id}/policy-requests`: submit a policy change proposal to a live remote Node.
pub async fn create_request(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    Path(id): Path<String>,
    Json(body): Json<CreateNodePolicyRequest>,
) -> Response {
    let detail = body.change.cli_assignment();
    let req = NodePolicyChangeRequest {
        change: body.change,
        requested_by: Some(caller.me.clone()),
    };
    run_policy_rpc(
        svc,
        id,
        caller,
        "create",
        Some(("policy_request", detail)),
        move |remote| Box::pin(async move { remote.request_policy_change(req).await }),
    )
    .await
}

/// `DELETE /api/nodes/{id}/policy-requests/{request_id}`: cancel a pending proposal on a live remote Node.
pub async fn cancel_request(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    Path((id, request_id)): Path<(String, String)>,
) -> Response {
    let detail = request_id.clone();
    run_policy_rpc(
        svc,
        id,
        caller,
        "cancel",
        Some(("policy_request_cancel", detail)),
        move |remote| Box::pin(async move { remote.cancel_policy_change(request_id).await }),
    )
    .await
}

/// `POST /api/nodes/{id}/policy/tighten`: immediately tighten a policy field without passkey or host confirmation.
pub async fn tighten(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    Path(id): Path<String>,
    Json(body): Json<TightenNodePolicyRequest>,
) -> Response {
    let req = NodePolicyTightenRequest {
        change: body.change,
        requested_by: Some(caller.me.clone()),
    };
    run_policy_rpc(svc, id, caller, "tighten", None, move |remote| {
        Box::pin(async move { remote.tighten_policy(req).await })
    })
    .await
}

/// `POST /api/nodes/{id}/policy/relax/start`: request a Node-issued WebAuthn challenge bound to the exact relaxation.
pub async fn relax_start(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<RelaxNodePolicyStartRequest>,
) -> Response {
    let (node_id, _) = match authorize_and_live_conn(&svc, &id, &caller.me).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let (_, origin) = match resolve_rp_origin(&svc, &headers) {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let remote = svc.fleet.remote(&node_id);
    let req = NodePolicyRelaxStartRequest {
        change: body.change,
        origin,
        requested_by: Some(caller.me),
    };
    let res = match tokio::time::timeout(POLICY_RPC_TIMEOUT, remote.start_policy_relax(req)).await {
        Ok(r) => r,
        Err(_) => {
            metrics::counter!(
                "steve_hub_node_policy_requests_total",
                "action" => "relax_start",
                "outcome" => "timeout"
            )
            .increment(1);
            return err(504, "timed out waiting for Node policy challenge");
        }
    };
    match res {
        Ok(challenge) => {
            metrics::counter!(
                "steve_hub_node_policy_requests_total",
                "action" => "relax_start",
                "outcome" => "ok"
            )
            .increment(1);
            no_store(&challenge)
        }
        Err(e) => {
            metrics::counter!(
                "steve_hub_node_policy_requests_total",
                "action" => "relax_start",
                "outcome" => "error"
            )
            .increment(1);
            map_node_err(e)
        }
    }
}

/// `POST /api/nodes/{id}/policy/relax/finish`: forward the WebAuthn assertion verbatim to the Node for verification.
pub async fn relax_finish(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<RelaxNodePolicyFinishRequest>,
) -> Response {
    let (node_id, conn) = match authorize_and_live_conn(&svc, &id, &caller.me).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let (_, origin) = match resolve_rp_origin(&svc, &headers) {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let req = NodePolicyRelaxFinishRequest {
        challenge_id: body.challenge_id,
        change: body.change,
        origin,
        assertion: body.assertion,
        requested_by: Some(caller.me.clone()),
    };
    run_policy_rpc_with_conn(
        svc,
        node_id,
        conn,
        caller,
        "relax_finish",
        None,
        move |remote| Box::pin(async move { remote.finish_policy_relax(req).await }),
    )
    .await
}

/// `POST /api/nodes/{id}/policy/passkeys/register/start`: issue a WebAuthn registration challenge for enrolling a Node policy passkey.
pub async fn passkey_register_start(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<RegisterNodePasskeyStartRequest>,
) -> Response {
    let (node_id, _) = match authorize_and_live_conn(&svc, &id, &caller.me).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let (rp_id, origin) = match resolve_rp_origin(&svc, &headers) {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let store = svc.store.clone();
    let ws = caller.ws.clone();
    let me = caller.me.clone();
    let user_display =
        match blocking(move || store.read(|r| UserRows(r).display_name(&ws, &me))).await {
            Ok(name) => name.unwrap_or_else(|| caller.me.clone()),
            Err(resp) => return *resp,
        };
    let remote = svc.fleet.remote(&node_id);
    let req = NodePolicyPasskeyRegisterStartRequest {
        label: body.label,
        rp_id,
        origin,
        user_id: caller.me.clone(),
        user_display,
        requested_by: Some(caller.me),
    };
    let res = match tokio::time::timeout(
        POLICY_RPC_TIMEOUT,
        remote.start_policy_passkey_register(req),
    )
    .await
    {
        Ok(r) => r,
        Err(_) => {
            metrics::counter!(
                "steve_hub_node_policy_requests_total",
                "action" => "passkey_reg_start",
                "outcome" => "timeout"
            )
            .increment(1);
            return err(
                504,
                "timed out waiting for Node passkey registration options",
            );
        }
    };
    match res {
        Ok(challenge) => {
            metrics::counter!(
                "steve_hub_node_policy_requests_total",
                "action" => "passkey_reg_start",
                "outcome" => "ok"
            )
            .increment(1);
            no_store(&challenge)
        }
        Err(e) => {
            metrics::counter!(
                "steve_hub_node_policy_requests_total",
                "action" => "passkey_reg_start",
                "outcome" => "error"
            )
            .increment(1);
            map_node_err(e)
        }
    }
}

/// `POST /api/nodes/{id}/policy/passkeys/register/finish`: forward attestation to the Node and queue for host approval (`steve node policy approve`).
pub async fn passkey_register_finish(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<RegisterNodePasskeyFinishRequest>,
) -> Response {
    let (node_id, conn) = match authorize_and_live_conn(&svc, &id, &caller.me).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let (_, origin) = match resolve_rp_origin(&svc, &headers) {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let req = NodePolicyPasskeyRegisterFinishRequest {
        challenge_id: body.challenge_id,
        origin,
        credential: body.credential,
        requested_by: Some(caller.me.clone()),
    };
    run_policy_rpc_with_conn(
        svc,
        node_id,
        conn,
        caller,
        "passkey_reg_finish",
        None,
        move |remote| Box::pin(async move { remote.finish_policy_passkey_register(req).await }),
    )
    .await
}

/// `DELETE /api/nodes/{id}/policy/passkeys/{key_id}`: immediately revoke an enrolled passkey on a live Node.
pub async fn passkey_revoke(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    Path((id, key_id)): Path<(String, String)>,
) -> Response {
    let req = NodePolicyPasskeyRevokeRequest {
        key_id,
        requested_by: Some(caller.me.clone()),
    };
    run_policy_rpc(svc, id, caller, "passkey_revoke", None, move |remote| {
        Box::pin(async move { remote.revoke_policy_passkey(req).await })
    })
    .await
}

#[derive(Deserialize)]
pub struct MaintenanceLogQuery {
    limit: Option<usize>,
}

/// `GET /api/nodes/{id}/maintenance-log`: read this Node's persisted maintenance & policy audit trail.
pub async fn maintenance_log(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    Path(id): Path<String>,
    Query(query): Query<MaintenanceLogQuery>,
) -> Response {
    let (node_id, _) = match authorize_owner(&svc, &id, &caller.me).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let limit = query
        .limit
        .unwrap_or(DEFAULT_MAINTENANCE_LOG_LIMIT)
        .clamp(1, MAX_MAINTENANCE_LOG_LIMIT);
    let store = svc.store.clone();
    let ws = caller.ws;
    let node_str = node_id.to_string();
    let resp = match blocking(move || {
        store.read(|r| {
            let rows = steve_store::nodes::list_audit(r, &node_str, limit)?;
            let mut names: HashMap<String, Option<String>> = HashMap::new();
            let unique_actors: HashSet<&str> = rows
                .iter()
                .filter_map(|row| row.actor.as_deref())
                .filter(|a| !a.starts_with("host"))
                .collect();
            for actor in unique_actors {
                let display = UserRows(r).display_name(&ws, actor)?;
                names.insert(actor.to_owned(), display);
            }
            let entries = rows
                .into_iter()
                .enumerate()
                .map(|(idx, row)| {
                    let policy = row
                        .what
                        .starts_with("policy_")
                        .then(|| {
                            row.safe_detail
                                .as_deref()
                                .and_then(|s| serde_json::from_str::<NodePolicyAuditEntry>(s).ok())
                        })
                        .flatten();
                    let entry_id = policy
                        .as_ref()
                        .map(|p| p.id.clone())
                        .unwrap_or_else(|| format!("na_{}_{idx}", row.at));
                    let actor_name = row
                        .actor
                        .as_deref()
                        .and_then(|a| names.get(a).and_then(|opt| opt.clone()));
                    let detail = if policy.is_some() {
                        None
                    } else {
                        row.safe_detail
                    };
                    NodeMaintenanceLogEntry {
                        id: entry_id,
                        at: row.at,
                        what: row.what,
                        actor: row.actor,
                        actor_name,
                        detail,
                        policy,
                    }
                })
                .collect();
            Ok(NodeMaintenanceLogResponse { entries })
        })
    })
    .await
    {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    metrics::counter!("steve_hub_node_maintenance_log_reads_total").increment(1);
    (StatusCode::OK, Json(resp)).into_response()
}
