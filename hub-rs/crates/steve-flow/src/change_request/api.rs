//! Platform-neutral HTTP endpoints for inspecting change-request pipeline state and timeline.

use std::sync::Arc;

use axum::extract::Path;
use axum::routing::get;
use axum::{Extension, Json, Router};
use steve_modules::{ApiError, ApiResult, Caller, Modules};
use steve_store::change_requests::ChangeRequests;
use steve_types::{ChangeRequestPipelineView, ChangeRequestTimelineResponse};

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
) -> ApiResult<Json<ChangeRequestPipelineView>> {
    let row = cx.read(|r| Ok(ChangeRequests(r).get(&caller.ws, &id)?))?;
    let row = row.ok_or_else(|| ApiError::not_found("change_request"))?;
    Ok(Json(row.to_pipeline_view(MAX_REWORK_ROUNDS)))
}

async fn timeline(
    Extension(caller): Extension<Caller>,
    Extension(cx): Cx,
    Path(id): Path<String>,
) -> ApiResult<Json<ChangeRequestTimelineResponse>> {
    let ws = caller.ws;
    let (state, entries) = cx.read(|r| {
        let mut repo = ChangeRequests(r);
        let state = repo
            .get(&ws, &id)?
            .map(|s| s.to_pipeline_view(MAX_REWORK_ROUNDS));
        let entries = repo.timeline(&ws, &id)?;
        Ok((state, entries))
    })?;
    Ok(Json(ChangeRequestTimelineResponse {
        state,
        timeline: entries,
    }))
}
