//! Node tags (B7): the owner labels each Node, the Hub's own (`local`) included; an item may ask
//! for a tag, and its new sessions go to a Node that carries it.
//!
//! - `GET /api/node-tags`: `{tags: {<node>: [..]}, item: ..}` for every Node.
//! - `PUT /api/node-tags/{node}` `{tags: [..]}`: the instance owner's only.
//! - `PUT /api/items/{id}/node-tag` `{tags: ["gpu", ..]}` (pass `{tags: []}` to clear).

use super::{AppState, Ctx};
use crate::error::ApiError;
use axum::{
    Extension, Json,
    body::Bytes,
    extract::{Path, State},
};
use serde::Deserialize;
use serde_json::{Value, json};

fn store(st: &AppState) -> Result<steve_store::Store, ApiError> {
    st.modules
        .as_ref()
        .map(|m| m.store.clone())
        .ok_or_else(|| ApiError::Json(503, "no store".into()))
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::Json(500, e.to_string())
}

pub async fn list(State(st): State<AppState>) -> Result<Json<Value>, ApiError> {
    let s = store(&st)?;
    let tags = tokio::task::spawn_blocking(move || s.read(|r| steve_store::nodes::all_tags(r)))
        .await
        .map_err(internal)?
        .map_err(internal)?;
    Ok(Json(json!({ "tags": tags })))
}

#[derive(Deserialize)]
pub struct Tags {
    tags: Vec<String>,
}

pub async fn set(
    State(st): State<AppState>,
    Extension(cx): Extension<Ctx>,
    Path(node): Path<String>,
    Json(b): Json<Tags>,
) -> Result<Json<Value>, ApiError> {
    if cx.user.get("role").and_then(Value::as_str) != Some("owner") {
        return Err(ApiError::Json(
            403,
            steve_i18n::t!("hub.node.tags_owner_only"),
        ));
    }
    if b.tags.len() > 32 {
        return Err(ApiError::bad_request(steve_i18n::t!("hub.node.tag_bad")));
    }
    let s = store(&st)?;
    let kept = tokio::task::spawn_blocking(move || {
        s.write(|tx| steve_store::nodes::set_tags(tx, &node, &b.tags))
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;
    Ok(Json(json!({ "tags": kept })))
}

/// Strictly validate `{ "tags": ["..."] }`, rejecting the removed legacy `tag` key and non-array inputs.
pub(crate) fn parse_required_tags_value(v: &Value) -> Result<Vec<String>, String> {
    let Some(obj) = v.as_object() else {
        return Err(steve_i18n::t!("hub.node.tags_field_required"));
    };
    if obj.contains_key("tag") {
        return Err(steve_i18n::t!("hub.node.tag_field_replaced"));
    }
    let Some(arr) = obj.get("tags").and_then(Value::as_array) else {
        return Err(steve_i18n::t!("hub.node.tags_field_required"));
    };
    if arr.len() > steve_core::gateway::MAX_NODE_TAGS_PER_ITEM {
        return Err(steve_i18n::t!("hub.node.tag_bad"));
    }
    let mut list = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(raw) = entry.as_str() else {
            return Err(steve_i18n::t!("hub.node.tag_bad"));
        };
        let Some(tag) = steve_store::nodes::tag_of(raw) else {
            return Err(steve_i18n::t!("hub.node.tag_bad"));
        };
        if !list.contains(&tag) {
            list.push(tag);
        }
    }
    Ok(list)
}

pub async fn set_item(
    State(st): State<AppState>,
    Extension(cx): Extension<Ctx>,
    Path(item): Path<String>,
    b: Bytes,
) -> Result<Json<Value>, ApiError> {
    super::items::own_item(&st, &cx.ws, &item).await?;
    let v = super::body(&b)?;
    let list = parse_required_tags_value(&v).map_err(ApiError::bad_request)?;
    let s = store(&st)?;
    let ok = tokio::task::spawn_blocking(move || {
        s.write(|w| steve_store::nodes::set_item_tags(w, &item, &list))
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;
    if !ok {
        return Err(ApiError::bad_request(steve_i18n::t!("hub.node.tag_bad")));
    }
    Ok(Json(json!({ "ok": true })))
}

/// Routes mounted behind the shared API login and body-limit layers.
pub(crate) fn routes() -> axum::Router<super::AppState> {
    use super::*;
    Router::new()
        .route("/node-tags", get(node_tags::list))
        .route("/node-tags/{node}", put(node_tags::set))
        .route("/items/{id}/node-tag", put(node_tags::set_item))
}
