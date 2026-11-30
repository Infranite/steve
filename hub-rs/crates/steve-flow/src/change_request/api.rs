//! Platform-neutral HTTP endpoints for inspecting change-request pipeline state and timeline.

use std::sync::Arc;

use axum::extract::Path;
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde_json::{Value, json};
use steve_modules::{ApiError, ApiResult, Caller, Modules};
use steve_store::change_requests::ChangeRequests;

use crate::FlowCx;

use super::events::MAX_REWORK_ROUNDS;

type Cx = Extension<Arc<FlowCx>>;

pub fn routes() -> Router<Modules> {
    Router::new()
        .route("/change-requests/{id}/state", get(state))
        .route("/change-requests/{id}/timeline", get(timeline))
}

async fn state(
    Extension(caller): Extension<Caller>,
    Extension(cx): Cx,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let row = cx.read(|r| {
        Ok(ChangeRequests(r)
            .get(&id)?
            .filter(|s| s.workspace_id == caller.ws))
    })?;
    let row = row.ok_or_else(|| ApiError::not_found("变更请求"))?;
    Ok(Json(json!(row.to_pipeline_view(MAX_REWORK_ROUNDS))))
}

async fn timeline(
    Extension(caller): Extension<Caller>,
    Extension(cx): Cx,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let ws = caller.ws;
    let (state, entries) = cx.read(|r| {
        let mut repo = ChangeRequests(r);
        let state = repo
            .get(&id)?
            .filter(|s| s.workspace_id == ws)
            .map(|s| s.to_pipeline_view(MAX_REWORK_ROUNDS));
        let entries = repo.timeline(&ws, &id)?;
        Ok((state, entries))
    })?;
    Ok(Json(json!({ "state": state, "timeline": entries })))
}
