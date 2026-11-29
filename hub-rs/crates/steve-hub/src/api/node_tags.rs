//! Node tags (B7): the owner labels each Node, the Hub's own (`local`) included; an item may ask
//! for a tag, and its new sessions go to a Node that carries it.
//!
//! - `GET /api/node-tags`: `{tags: {<node>: [..]}, item: ..}` for every Node.
//! - `PUT /api/node-tags/{node}` `{tags: [..]}`: the instance owner's only.
//! - `PUT /api/items/{id}/node-tag` `{tag: "gpu" | null}`.

use super::{AppState, Ctx};
use crate::error::ApiError;
use axum::{
    Extension, Json,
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

#[derive(Deserialize)]
pub struct ItemTag {
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
}

pub async fn set_item(
    State(st): State<AppState>,
    Path(item): Path<String>,
    Json(b): Json<ItemTag>,
) -> Result<Json<Value>, ApiError> {
    let s = store(&st)?;
    let list = match b.tags {
        Some(tags) => tags
            .into_iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect(),
        None => b
            .tag
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|t| vec![t.to_string()])
            .unwrap_or_default(),
    };
    if list.len() > steve_core::gateway::MAX_NODE_TAGS_PER_ITEM {
        return Err(ApiError::bad_request(steve_i18n::t!("hub.node.tag_bad")));
    }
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
