//! `/api/plugins`: the libraries, what they offer, what is installed, rollback and connecting.
//!
//! | Route | Who | What |
//! |---|---|---|
//! | `GET /plugins` | anyone signed in | libraries, their plugins, what is installed, the caller's own connections |
//! | `GET /plugins/themes` | anyone signed in | the manifests of the installed theme plugins |
//! | `POST /plugins/stores` `{address, auth_token?}` | owner | add a public or private library (its v2 index is read first) |
//! | `POST /plugins/stores/reset` | owner | reset an unreadable plugin library list file (`stores.json`) so libraries can be re-added |
//! | `POST /plugins/leftovers/remove` `{kind, store?, plugin?, id?}` | owner | remove an unsupported non-v2 leftover install or instance, revoking exact-matched instance Vault credentials |
//! | `POST /plugins/stores/{store}/refresh` | owner | read its index again |
//! | `DELETE /plugins/stores/{store}` | owner | remove a library nothing is installed from |
//! | `POST /plugins/installed/{store}/{plugin}` `{version?}` | owner | install or upgrade to the latest compatible (or named) version |
//! | `POST /plugins/installed/{store}/{plugin}/rollback` `{version?}` | owner | roll back to the cached previous version (or a named historical version) |
//! | `PUT /plugins/installed/{store}/{plugin}/companion` `{config}` | owner | configure and start (or reconfigure) a plugin's shared companion daemon |
//! | `DELETE /plugins/installed/{store}/{plugin}` (`?purge_data=true`) | owner | uninstall a plugin nobody is connected through |
//! | `POST /plugins/installed/{store}/{plugin}/connect` `{config, companion_config?, identity?}` | anyone signed in | start it with these settings and connect it as the caller |

use std::collections::BTreeMap;

use axum::body::Bytes;
use axum::extract::{Path, Query};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use steve_channels::adapters::ext_ws::wire::Identity;
use steve_modules::accounts::connections::Connections;
use steve_modules::{Body, Caller, Modules};
use zeroize::Zeroizing;

use super::{LeftoverTarget, Plugins, Refused};
use crate::api::Ctx;
use crate::error::ApiError;

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        match self {
            Refused::NotFound(msg) => ApiError::Json(404, msg),
            Refused::Rule(status, msg) => ApiError::Json(status, msg),
            Refused::Coded(status, code, msg) => {
                let st = axum::http::StatusCode::from_u16(status)
                    .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
                return (st, Json(json!({"error": msg, "code": code}))).into_response();
            }
            Refused::Connection(e) => return e.into_response(),
        }
        .into_response()
    }
}

pub fn routes(plugins: Plugins, conns: Connections) -> Router<Modules> {
    Router::new()
        .route("/plugins", get(list))
        .route("/plugins/themes", get(themes))
        .route("/plugins/stores", post(add_store))
        .route("/plugins/stores/reset", post(reset_stores))
        .route("/plugins/leftovers/remove", post(remove_leftover))
        .route("/plugins/stores/{store}", delete(remove_store))
        .route("/plugins/stores/{store}/refresh", post(refresh))
        .route(
            "/plugins/installed/{store}/{plugin}",
            post(install).delete(uninstall),
        )
        .route(
            "/plugins/installed/{store}/{plugin}/rollback",
            post(rollback),
        )
        .route(
            "/plugins/installed/{store}/{plugin}/companion",
            put(configure_companion),
        )
        .route("/plugins/installed/{store}/{plugin}/connect", post(connect))
        .layer(Extension(plugins))
        .layer(Extension(conns))
}

fn is_owner(cx: &Ctx) -> bool {
    cx.user.get("role").and_then(Value::as_str) == Some("owner")
}

/// Installing a plugin runs a program as the Hub's user, and a library is where programs come
/// from: both are the instance owner's.
fn owner(cx: &Ctx) -> Result<(), Refused> {
    if is_owner(cx) {
        Ok(())
    } else {
        Err(Refused::Rule(403, steve_i18n::t!("hub.plugins.owner_only")))
    }
}

fn optional_body<T: Default + serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, Refused> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(bytes).map_err(|e| Refused::Rule(400, format!("invalid body: {e}")))
}

async fn list(
    Extension(p): Extension<Plugins>,
    Extension(cx): Extension<Ctx>,
    who: Caller,
) -> Result<Json<Value>, Refused> {
    let owner = is_owner(&cx);
    tokio::task::spawn_blocking(crate::metrics::carry(steve_i18n::carry(move || {
        p.list(&who, owner)
    })))
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "plugin list blocking task failed");
        Refused::Rule(500, steve_i18n::t!("hub.plugins.list_failed"))
    })?
    .map(Json)
}

async fn themes(Extension(p): Extension<Plugins>, _who: Caller) -> Result<Json<Value>, Refused> {
    p.themes()
        .map(|t| Json(json!({"themes": t})))
        .map_err(|e| Refused::Rule(500, format!("{e:#}")))
}

#[derive(Deserialize)]
struct AddStore {
    address: String,
    #[serde(default)]
    auth_token: Option<Zeroizing<String>>,
}

async fn add_store(
    Extension(p): Extension<Plugins>,
    Extension(cx): Extension<Ctx>,
    who: Caller,
    Body(b): Body<AddStore>,
) -> Result<Json<Value>, Refused> {
    owner(&cx)?;
    let rec = p.add_store(&who, &b.address, b.auth_token).await?;
    Ok(Json(json!({"id": rec.id, "private": rec.private})))
}

async fn refresh(
    Extension(p): Extension<Plugins>,
    Extension(cx): Extension<Ctx>,
    who: Caller,
    Path(store): Path<String>,
) -> Result<Json<Value>, Refused> {
    owner(&cx)?;
    let rec = p.refresh(&who, &store).await?;
    Ok(Json(json!({
        "id": rec.id,
        "checked": rec.checked,
        "error": rec.error,
        "error_code": rec.error_code,
        "needs_refresh": rec.needs_refresh,
    })))
}

async fn reset_stores(
    Extension(p): Extension<Plugins>,
    Extension(cx): Extension<Ctx>,
    who: Caller,
) -> Result<Json<Value>, Refused> {
    owner(&cx)?;
    p.reset_stores(&who).await?;
    Ok(Json(json!({"ok": true, "reset": true})))
}

async fn remove_leftover(
    Extension(p): Extension<Plugins>,
    Extension(cx): Extension<Ctx>,
    who: Caller,
    Body(target): Body<LeftoverTarget>,
) -> Result<Json<Value>, Refused> {
    owner(&cx)?;
    let res = p.remove_leftover(&who, target).await?;
    Ok(Json(json!({
        "ok": true,
        "revoked_vault_items": res.revoked_vault_items,
    })))
}

async fn remove_store(
    Extension(p): Extension<Plugins>,
    Extension(cx): Extension<Ctx>,
    who: Caller,
    Path(store): Path<String>,
) -> Result<Json<Value>, Refused> {
    owner(&cx)?;
    p.remove_store(&who, &store).await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Default, Deserialize)]
struct VersionBody {
    #[serde(default)]
    version: Option<String>,
}

async fn install(
    Extension(p): Extension<Plugins>,
    Extension(cx): Extension<Ctx>,
    who: Caller,
    Path((store, plugin)): Path<(String, String)>,
    body: Bytes,
) -> Result<Json<Value>, Refused> {
    owner(&cx)?;
    let b: VersionBody = optional_body(&body)?;
    let done = p
        .install(&who, &store, &plugin, b.version.as_deref())
        .await?;
    Ok(Json(json!({
        "version": done.current.version.version,
        "previous_version": done.previous.as_ref().map(|v| &v.version.version),
        "installed": done.current.installed,
    })))
}

async fn rollback(
    Extension(p): Extension<Plugins>,
    Extension(cx): Extension<Ctx>,
    who: Caller,
    Path((store, plugin)): Path<(String, String)>,
    body: Bytes,
) -> Result<Json<Value>, Refused> {
    owner(&cx)?;
    let b: VersionBody = optional_body(&body)?;
    let done = p
        .rollback(&who, &store, &plugin, b.version.as_deref())
        .await?;
    Ok(Json(json!({
        "version": done.current.version.version,
        "previous_version": done.previous.as_ref().map(|v| &v.version.version),
        "installed": done.current.installed,
    })))
}

#[derive(Deserialize)]
struct CompanionConfigBody {
    #[serde(default)]
    config: BTreeMap<String, zeroize::Zeroizing<String>>,
}

async fn configure_companion(
    Extension(p): Extension<Plugins>,
    Extension(cx): Extension<Ctx>,
    who: Caller,
    Path((store, plugin)): Path<(String, String)>,
    Body(b): Body<CompanionConfigBody>,
) -> Result<Json<Value>, Refused> {
    owner(&cx)?;
    p.configure_companion(&who, &store, &plugin, b.config)
        .await
        .map(Json)
}

#[derive(Default, Deserialize)]
struct UninstallQuery {
    #[serde(default)]
    purge_data: bool,
}

async fn uninstall(
    Extension(p): Extension<Plugins>,
    Extension(cx): Extension<Ctx>,
    who: Caller,
    Path((store, plugin)): Path<(String, String)>,
    Query(q): Query<UninstallQuery>,
) -> Result<Json<Value>, Refused> {
    owner(&cx)?;
    p.uninstall(&who, &store, &plugin, q.purge_data).await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct Connect {
    #[serde(default)]
    config: BTreeMap<String, zeroize::Zeroizing<String>>,
    #[serde(default)]
    companion_config: Option<BTreeMap<String, zeroize::Zeroizing<String>>>,
    #[serde(default)]
    identity: Option<Identity>,
}

async fn connect(
    Extension(p): Extension<Plugins>,
    Extension(conns): Extension<Connections>,
    Extension(cx): Extension<Ctx>,
    who: Caller,
    Path((store, plugin)): Path<(String, String)>,
    Body(b): Body<Connect>,
) -> Result<Json<Value>, Refused> {
    p.connect(
        &conns,
        &who,
        is_owner(&cx),
        &store,
        &plugin,
        b.identity,
        b.config,
        b.companion_config,
    )
    .await
    .map(Json)
}
