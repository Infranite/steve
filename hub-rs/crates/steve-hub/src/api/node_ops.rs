//! Owner-authenticated HTTP endpoints shared with coordinator Node-channel operations and
//! UI maintenance/sign-in panels (`GET /api/node-maintenance/{id}`, `/api/node-harnesses/{id}/{harness}/login*`).

use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use steve_modules::Caller;
use steve_types::devices::{HarnessLoginView, NodeMaintenanceResponse};

use super::AppState;
use crate::error::ApiError;

#[derive(Debug, Deserialize)]
pub(crate) struct MaintenanceQuery {
    pub before_id: Option<i64>,
    pub limit: Option<u32>,
}

fn require_ops(
    st: &AppState,
) -> Result<&std::sync::Arc<crate::nodes::ops::NodeOpsService>, ApiError> {
    st.node_ops.as_ref().ok_or_else(|| {
        ApiError::Contract(steve_types::Error::new(
            steve_types::Code::Unavailable,
            "node operations service unavailable",
        ))
    })
}

pub(crate) async fn get_maintenance(
    State(st): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    Query(q): Query<MaintenanceQuery>,
) -> Result<Json<NodeMaintenanceResponse>, ApiError> {
    let ops = require_ops(&st)?;
    let resp = ops
        .maintenance_log(&caller.me, &id, q.before_id, q.limit)
        .await
        .map_err(|e| e.into_api_error())?;
    Ok(Json(resp))
}

pub(crate) async fn start_harness_login(
    State(st): State<AppState>,
    caller: Caller,
    Path((id, harness)): Path<(String, String)>,
) -> Result<Json<HarnessLoginView>, ApiError> {
    let ops = require_ops(&st)?;
    let view = ops
        .start_harness_login(&caller.me, &caller.ws, &id, &harness)
        .await
        .map_err(|e| e.into_api_error())?;
    Ok(Json(view))
}

pub(crate) async fn get_harness_login(
    State(st): State<AppState>,
    caller: Caller,
    Path((id, harness, op)): Path<(String, String, String)>,
) -> Result<Json<HarnessLoginView>, ApiError> {
    let ops = require_ops(&st)?;
    let view = ops
        .harness_login_status(&caller.me, &id, &harness, &op)
        .await
        .map_err(|e| e.into_api_error())?;
    Ok(Json(view))
}

pub(crate) async fn delete_harness_login(
    State(st): State<AppState>,
    caller: Caller,
    Path((id, harness, op)): Path<(String, String, String)>,
) -> Result<Json<HarnessLoginView>, ApiError> {
    let ops = require_ops(&st)?;
    let view = ops
        .cancel_harness_login(&caller.me, &id, &harness, &op)
        .await
        .map_err(|e| e.into_api_error())?;
    Ok(Json(view))
}

pub(crate) fn routes() -> axum::Router<AppState> {
    use super::*;
    Router::new()
        .route("/node-maintenance/{id}", get(node_ops::get_maintenance))
        .route(
            "/node-harnesses/{id}/{harness}/login",
            post(node_ops::start_harness_login),
        )
        .route(
            "/node-harnesses/{id}/{harness}/login/{op}",
            get(node_ops::get_harness_login).delete(node_ops::delete_harness_login),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::extract::Request;
    use axum::middleware::{self, Next};
    use axum::response::Response;
    use steve_node_api::testkit::FakeNode;
    use steve_node_api::{Capacity, FEATURE_HARNESS_LOGIN};

    async fn caller(mut req: Request, next: Next) -> Response {
        let me = req
            .headers()
            .get("x-test-user")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("owner")
            .to_string();
        req.extensions_mut().insert(Caller {
            ws: steve_store::WS.into(),
            me,
        });
        next.run(req).await
    }

    #[tokio::test]
    async fn node_ops_http_login_and_maintenance_endpoints_enforce_owner_and_work() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = std::sync::Arc::new(
            crate::config::Config::from_vars(|k| {
                (k == "STEVE_HOME").then(|| dir.path().join("hub").display().to_string())
            })
            .unwrap(),
        );
        let caches = std::sync::Arc::new(steve_runtime::cache::Caches::new(cfg.cache));
        let bus = crate::bus::Bus::new(caches);
        let store = steve_store::Store::open(
            dir.path().join("steve.sqlite3"),
            crate::wire::store::BusPublisher(bus.clone()),
        )
        .unwrap();
        store.ensure_workspace().unwrap();
        let owner_id = store
            .users()
            .create("owner", "Owner", None, "owner")
            .unwrap();
        let guest_id = store
            .users()
            .create("guest", "Guest", None, "member")
            .unwrap();

        let fake = FakeNode::new("local");
        fake.set_capacity(Capacity {
            sessions: 4,
            jobs: 0,
            execs: 1,
        });
        fake.set_features(vec![FEATURE_HARNESS_LOGIN.into()]);
        let (ops, worker) = crate::nodes::ops::NodeOpsService::new(
            store.clone(),
            None,
            Some(fake.clone() as std::sync::Arc<dyn steve_node_api::Node>),
            bus.clone(),
        );
        let _task = worker.spawn();
        let st = AppState::new(
            cfg.clone(),
            crate::wire::store::StoreBackend(store),
            crate::wire::core::CoreDomain::for_test(&cfg, ops_store(&dir), &bus, None),
            bus,
        )
        .with_node_ops(Some(ops));

        let app = Router::new()
            .merge(routes())
            .with_state(st)
            .layer(middleware::from_fn(caller));
        let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", sock.local_addr().unwrap());
        let srv = tokio::spawn(async move {
            axum::serve(sock, app).await.unwrap();
        });
        let http = reqwest::Client::new();

        // Guest receives 403 Forbidden.
        let r = http
            .post(format!("{base}/node-harnesses/local/codex/login"))
            .header("x-test-user", &guest_id)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403);

        // Owner starts Device Flow login, polls status, and deletes/cancels.
        let started: HarnessLoginView = http
            .post(format!("{base}/node-harnesses/local/codex/login"))
            .header("x-test-user", &owner_id)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            started.mode,
            steve_types::devices::HarnessLoginMode::DeviceFlow
        );
        let op = started.operation.unwrap();

        let polled: HarnessLoginView = http
            .get(format!("{base}/node-harnesses/local/codex/login/{op}"))
            .header("x-test-user", &owner_id)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(polled.user_code.as_deref(), Some("ABCD-1234"));

        let cancelled: HarnessLoginView = http
            .delete(format!("{base}/node-harnesses/local/codex/login/{op}"))
            .header("x-test-user", &owner_id)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            cancelled.status,
            steve_types::devices::HarnessLoginStatusKind::Cancelled
        );

        let log: NodeMaintenanceResponse = http
            .get(format!("{base}/node-maintenance/local?limit=10"))
            .header("x-test-user", &owner_id)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(log.node, "local");
        assert!(log.records.len() >= 2);

        srv.abort();
        _task.stop();
    }

    fn ops_store(dir: &tempfile::TempDir) -> steve_store::Store {
        let s =
            steve_store::Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher)
                .unwrap();
        s.ensure_workspace().unwrap();
        s
    }
}
