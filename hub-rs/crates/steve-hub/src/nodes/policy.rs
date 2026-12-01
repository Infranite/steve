//! Hub HTTP endpoints and live sync for remote Node execution policy change proposals.
//!
//! Security boundary:
//! - Hub endpoints only create or cancel pending proposals on paired remote Nodes; Hub never exposes
//!   approve/reject/set endpoints and cannot modify `<STEVE_HOME>/policy.json` without host
//!   confirmation on the Node machine.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::response::Response;
use serde_json::json;
use steve_modules::Caller;
use steve_node_api::{
    Code, Discovery as _, HostInfo, NodeId, NodePolicyChangeRequest, NodePolicyState,
};
use steve_node_wire::Conn;
use steve_store::StoreError;
use steve_types::devices::CreateNodePolicyRequest;

use super::{NodeService, now};
use crate::error::json_response;

const POLICY_RPC_TIMEOUT: Duration = Duration::from_secs(10);

fn err(status: u16, msg: impl Into<String>) -> Response {
    json_response(status, &json!({ "error": msg.into() }))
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
        "This Node version does not support Hub policy requests; update the Node or run `steve node policy` on that machine."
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

async fn authorize_and_live_conn(
    svc: &Arc<NodeService>,
    id: &str,
    me: &str,
) -> Result<(NodeId, Arc<Conn>), Box<Response>> {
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

/// Refreshes Hub host info, cached capabilities, and harness caches after a Node policy change.
pub(super) async fn sync_node_policy(svc: Arc<NodeService>, node: NodeId, conn: Arc<Conn>) {
    svc.fleet.remote(&node).invalidate_capabilities();
    let (caps_changed, learned_host) = tokio::join!(
        super::listener::refresh_capabilities(&svc, &node, &conn),
        super::listener::learn_host(svc.clone(), node.clone(), conn.clone()),
    );
    let learned = learned_host.is_some();
    if let Some(cb) = svc.policy_refresh.get() {
        cb(node.as_str());
    }
    if !learned || caps_changed {
        super::tell(&svc.store, node.as_str()).await;
    }
    metrics::counter!(
        "steve_hub_node_policy_sync_total",
        "learned" => if learned { "true" } else { "false" }
    )
    .increment(1);
}

async fn update_host_policy_in_store(
    svc: &Arc<NodeService>,
    node: &NodeId,
    generation: u64,
    policy: &NodePolicyState,
) -> bool {
    if svc.registry.current(node.as_str()) != Some(generation) {
        return false;
    }
    let store = svc.store.clone();
    let node_str = node.to_string();
    let policy = policy.clone();
    let res = tokio::task::spawn_blocking(move || {
        store.write::<_, StoreError>(|tx| {
            let Some(row) = steve_store::nodes::get(tx, &node_str)? else {
                return Ok(false);
            };
            let Some(host_json) = row.host.as_deref() else {
                return Ok(false);
            };
            let Ok(mut host) = serde_json::from_str::<HostInfo>(host_json) else {
                return Ok(false);
            };
            host.policy = Some(policy);
            let text = serde_json::to_string(&host)
                .map_err(|e| StoreError::Rejected(format!("encoding host info: {e}")))?;
            steve_store::node_directory::set_host(tx, &node_str, generation as i64, &text)?;
            Ok(true)
        })
    })
    .await;
    match res {
        Ok(Ok(updated)) => updated,
        Ok(Err(e)) => {
            tracing::warn!(node = %node, "updating cached node host policy failed: {e}");
            false
        }
        Err(e) => {
            tracing::warn!(node = %node, "updating cached node host policy panicked: {e}");
            false
        }
    }
}

async fn run_policy_rpc<F>(
    svc: Arc<NodeService>,
    id: String,
    caller: Caller,
    action: &'static str,
    audit_what: &'static str,
    audit_detail: String,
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
            let store = svc.store.clone();
            let node_str = node_id.to_string();
            let me = caller.me.clone();
            match tokio::task::spawn_blocking(move || {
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
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    tracing::warn!(
                        node = %node_id,
                        action = audit_what,
                        "auditing node policy action failed: {e}"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        node = %node_id,
                        action = audit_what,
                        "auditing node policy task panicked: {e}"
                    );
                }
            }
            metrics::counter!(
                "steve_hub_node_policy_requests_total",
                "action" => action,
                "outcome" => "ok"
            )
            .increment(1);
            if !update_host_policy_in_store(&svc, &node_id, conn.generation(), &policy).await {
                sync_node_policy(svc, node_id, conn).await;
            }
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
        "policy_request",
        detail,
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
        "policy_request_cancel",
        detail,
        move |remote| Box::pin(async move { remote.cancel_policy_change(request_id).await }),
    )
    .await
}
