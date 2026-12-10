//! Workspace owners administer Bot bindings and Team presets. Reading a candidate changes nothing.
use axum::{
    Extension, Json,
    extract::{Path, State},
    response::IntoResponse,
};
use serde::Deserialize;
use serde_json::{Value, json};
use steve_store::{
    Members, Read, Store, StoreError, W, bot_admin,
    bot_dispatch::{self, Member},
};
use steve_types::devices::{MaintenanceLogCategory, MaintenanceLogOutcome, SetNodeBotBinding};

use super::{ApiResult, AppState, Ctx, ok};
use crate::error::ApiError;
use crate::wire::core::{BotNodeCandidates, BotNodeState};

pub(super) fn store(st: &AppState) -> Option<&Store> {
    st.modules.as_ref().map(|m| &m.store)
}

fn required_store(st: &AppState) -> Result<Store, ApiError> {
    store(st)
        .cloned()
        .ok_or_else(|| ApiError::Json(503, "Bot Team storage unavailable".into()))
}

fn error(e: StoreError) -> ApiError {
    match e {
        StoreError::NotFound(_) => ApiError::not_found(steve_i18n::t!("hub.dispatch.not_found")),
        StoreError::Conflict(s) => ApiError::Json(409, s),
        e => {
            tracing::error!("Bot dispatch: {e}");
            ApiError::internal(steve_i18n::t!("hub.error.generic"))
        }
    }
}

async fn operate(f: impl FnOnce() -> Result<Value, ApiError> + Send + 'static) -> ApiResult {
    let value = tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??;
    ok(value)
}

fn is_bot(c: &mut impl Read, ws: &str, id: &str) -> steve_store::Result<bool> {
    bot_admin::selectable(c, ws, id)
}

fn is_owner(c: &mut impl Read, ws: &str, user: &str) -> steve_store::Result<bool> {
    Members::new(c).is_owner(ws, user)
}

pub async fn list(State(st): State<AppState>, Extension(cx): Extension<Ctx>) -> ApiResult {
    let s = required_store(&st)?;
    operate(move || {
        s.read(|c| {
            let mut teams = bot_dispatch::teams(c, &cx.ws)?;
            // A previously private workspace can gain members. Hide stale remote grants in
            // preset reads too; do not turn an empty restricted list into "all bound Nodes".
            for member in teams.iter_mut().flat_map(|team| &mut team.members) {
                if let Some(nodes) = &mut member.nodes {
                    let mut visible = Vec::with_capacity(nodes.len());
                    for node in nodes.drain(..) {
                        if node == "local"
                            || crate::wire::node_binding::node_takes(c, &node, &cx.ws)?
                        {
                            visible.push(node);
                        }
                    }
                    *nodes = visible;
                }
            }
            Ok(json!({
                "teams":teams,
                "default":bot_dispatch::selected(c, &cx.ws, None)?.map(|t| t.id),
                "editable":is_owner(c, &cx.ws, &cx.me)?,
            }))
        })
        .map_err(error)
    })
    .await
}

pub async fn dispatch_nodes(
    State(st): State<AppState>,
    Extension(cx): Extension<Ctx>,
) -> ApiResult {
    let list = st.domain.dispatch_nodes(&cx.ws).await?;
    Ok(Json(list).into_response())
}

pub async fn candidates(
    State(st): State<AppState>,
    Extension(cx): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    let s = required_store(&st)?;
    let own = s.read(|c| is_bot(c, &cx.ws, &id)).map_err(error)?;
    if !own {
        return Err(ApiError::not_found(steve_i18n::t!(
            "hub.dispatch.not_found"
        )));
    }
    #[derive(serde::Serialize)]
    struct CandidateList {
        #[serde(flatten)]
        nodes: BotNodeCandidates,
        editable: bool,
    }
    Ok(Json(CandidateList {
        nodes: st.domain.bot_nodes(&cx.ws, &id).await?,
        editable: s.read(|c| is_owner(c, &cx.ws, &cx.me)).map_err(error)?,
    })
    .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bindings {
    /// In priority order; empty: the Bot runs nowhere.
    nodes: Vec<String>,
}

fn identifiers(choices: &[String]) -> bool {
    choices.len() <= 32
        && choices.iter().enumerate().all(|(i, n)| {
            steve_node_api::NodeId::new(n.clone()).is_ok() && !choices[..i].contains(n)
        })
}

fn require_owner(c: &mut impl Read, cx: &Ctx) -> Result<(), ApiError> {
    if !is_owner(c, &cx.ws, &cx.me).map_err(error)? {
        return Err(ApiError::Json(
            403,
            steve_i18n::t!("hub.dispatch.owner_only"),
        ));
    }
    Ok(())
}

pub async fn set_bindings(
    State(st): State<AppState>,
    Extension(cx): Extension<Ctx>,
    Path(id): Path<String>,
    Json(b): Json<Bindings>,
) -> ApiResult {
    let s = required_store(&st)?;
    let nodes = b.nodes;
    if !identifiers(&nodes) {
        return Err(bad());
    }
    if !s.read(|c| is_owner(c, &cx.ws, &cx.me)).map_err(error)? {
        return Err(ApiError::Json(
            403,
            steve_i18n::t!("hub.dispatch.owner_only"),
        ));
    }
    if !s.read(|c| is_bot(c, &cx.ws, &id)).map_err(error)? {
        return Err(ApiError::not_found(steve_i18n::t!(
            "hub.dispatch.not_found"
        )));
    }
    let report = if nodes.is_empty() {
        Vec::new()
    } else {
        st.domain.bot_nodes(&cx.ws, &id).await?.candidates
    };
    operate(move || {
        let result: Result<Value, DispatchWriteError> = s.write(|tx| {
            require_owner(tx, &cx)?;
            if !is_bot(tx, &cx.ws, &id)? {
                return Err(StoreError::NotFound("Bot").into());
            }
            let old = bot_dispatch::bindings(tx, &cx.ws, &id)?;
            for node in nodes.iter().filter(|id| !old.contains(id)) {
                if (node != "local" && !crate::wire::node_binding::node_takes(tx, node, &cx.ws)?)
                    || !report
                        .iter()
                        .any(|r| &r.id == node && r.state == BotNodeState::Candidate)
                {
                    return Err(
                        ApiError::Json(409, steve_i18n::t!("hub.dispatch.not_candidate")).into(),
                    );
                }
            }
            bot_admin::set_bindings(tx, &cx.ws, &id, &nodes)?;
            audit(tx, &cx, "bot.nodes", &id, &json!({"nodes":nodes}))?;
            tx.emit(steve_types::DomainEvent::from(
                steve_types::ConfigEvent::Bot {
                    ws: cx.ws.clone().into(),
                    id: {
                        let value: String = id;
                        steve_types::BotId::from(value)
                    },
                },
            ));
            Ok(json!({"ok":true}))
        });
        result.map_err(Into::into)
    })
    .await
}

#[derive(Debug, thiserror::Error)]
enum DispatchWriteError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Api(#[from] ApiError),
}

impl From<DispatchWriteError> for ApiError {
    fn from(e: DispatchWriteError) -> Self {
        match e {
            DispatchWriteError::Store(e) => error(e),
            DispatchWriteError::Api(e) => e,
        }
    }
}

fn bad() -> ApiError {
    ApiError::bad_request(steve_i18n::t!("hub.dispatch.invalid"))
}

fn audit(
    c: &mut W<'_>,
    cx: &Ctx,
    action: &str,
    id: &str,
    detail: &Value,
) -> steve_store::Result<()> {
    c.audit(&cx.ws, &cx.me, action, id, detail)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preset {
    name: String,
    members: Vec<Member>,
}

pub async fn create(
    State(st): State<AppState>,
    Extension(cx): Extension<Ctx>,
    Json(b): Json<Preset>,
) -> ApiResult {
    save(st, cx, None, b).await
}

pub async fn update(
    State(st): State<AppState>,
    Extension(cx): Extension<Ctx>,
    Path(id): Path<String>,
    Json(b): Json<Preset>,
) -> ApiResult {
    save(st, cx, Some(id), b).await
}

async fn save(st: AppState, cx: Ctx, id: Option<String>, b: Preset) -> ApiResult {
    let s = required_store(&st)?;
    let name = b.name.trim().to_string();
    let members = b.members;
    let ids: Vec<_> = members.iter().map(|m| m.bot.clone()).collect();
    if name.is_empty()
        || name.chars().count() > 80
        || name.chars().any(char::is_control)
        || members.is_empty()
        || !identifiers(&ids)
        || members
            .iter()
            .filter_map(|m| m.nodes.as_ref())
            .any(|n| !identifiers(n))
    {
        return Err(bad());
    }
    operate(move || -> Result<Value, ApiError> {
        let result: Result<Value, DispatchWriteError> = s.write(|tx| {
            require_owner(tx, &cx)?;
            for m in &members {
                if bot_admin::is_main_bot(tx, &cx.ws, &m.bot)? {
                    return Err(ApiError::Contract(
                        steve_types::ConfigReason::team_member_main_bot(steve_i18n::t!(
                            "hub.dispatch.team_member_main_bot"
                        )),
                    )
                    .into());
                }
                if !is_bot(tx, &cx.ws, &m.bot)? {
                    return Err(StoreError::NotFound("Bot").into());
                }
                if let Some(nodes) = &m.nodes {
                    let bound = bot_dispatch::bindings(tx, &cx.ws, &m.bot)?;
                    for id in nodes {
                        if !bound.contains(id)
                            || (id != "local"
                                && !crate::wire::node_binding::node_takes(tx, id, &cx.ws)?)
                        {
                            return Err(ApiError::Json(
                                409,
                                steve_i18n::t!("hub.dispatch.not_bound"),
                            )
                            .into());
                        }
                    }
                }
            }
            let id = bot_admin::save(tx, &cx.ws, id.as_deref(), &name, &members)?;
            audit(
                tx,
                &cx,
                "bot.team.save",
                &id,
                &json!({"name": name, "members": members}),
            )?;
            tx.emit(steve_types::DomainEvent::from(
                steve_types::ConfigEvent::Settings {
                    ws: cx.ws.clone().into(),
                    id: {
                        let value: String = cx.ws.clone();
                        steve_types::WorkspaceId::from(value)
                    },
                },
            ));
            Ok(json!({"id":id,"name":name,"members":members}))
        });
        result.map_err(Into::into)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefaultTeam {
    team: String,
}

pub async fn set_default(
    State(st): State<AppState>,
    Extension(cx): Extension<Ctx>,
    Json(b): Json<DefaultTeam>,
) -> ApiResult {
    let s = required_store(&st)?;
    operate(move || {
        let result: Result<Value, DispatchWriteError> = s.write(|tx| {
            require_owner(tx, &cx)?;
            let team = bot_dispatch::selected(tx, &cx.ws, Some(&b.team))?;
            bot_admin::set_default(tx, &cx.ws, team.as_ref().map(|team| team.id.as_str()))?;
            audit(tx, &cx, "bot.team.default", &b.team, &json!({}))?;
            tx.emit(steve_types::DomainEvent::from(
                steve_types::ConfigEvent::Settings {
                    ws: cx.ws.clone().into(),
                    id: {
                        let value: String = cx.ws.clone();
                        steve_types::WorkspaceId::from(value)
                    },
                },
            ));
            Ok(json!({"default":b.team}))
        });
        result.map_err(Into::into)
    })
    .await
}

/// The Team snapshot belongs to this item. Placement explanations are in the projected views.
pub(super) fn item_dispatch(store: &Store, id: &str, ws: &str) -> steve_store::Result<Value> {
    store.read(|c| {
        let team = bot_dispatch::item_team(c, id)?;
        let blocked = bot_dispatch::creation_blocked(c, ws, id)?;
        Ok(json!({
            "team": team.map(|(t, source)| json!({"id":t.id,"name":t.name,"source":source})),
            "blocked": blocked,
        }))
    })
}

async fn confirm_proposal(
    State(st): State<AppState>,
    Extension(cx): Extension<Ctx>,
    Path(id): Path<String>,
    Json(edit): Json<steve_types::ConfirmBotProposal>,
) -> ApiResult {
    let valid = |value: &str, max| {
        !value.trim().is_empty()
            && value.chars().count() <= max
            && !value.chars().any(char::is_control)
    };
    if !valid(&edit.name, 40)
        || edit.role.chars().count() > 200
        || edit.specialties.len() > 12
        || !edit.specialties.iter().all(|t| valid(t, 48))
        || !valid(&edit.harness, 80)
        || edit.model.as_ref().is_some_and(|m| !valid(m, 256))
        || edit
            .perm_mode
            .as_deref()
            .is_some_and(|mode| !matches!(mode, "ask" | "plan"))
    {
        return Err(bad());
    }
    let bot = st
        .domain
        .confirm_bot_proposal(cx.ws, cx.me, id, edit)
        .await?;
    ok(json!({ "id": bot }))
}

/// Returns per-Bot dispatch eligibility and current bindings for `node_id`.
pub async fn node_dispatch(
    State(st): State<AppState>,
    Extension(cx): Extension<Ctx>,
    Path(node_id): Path<String>,
) -> ApiResult {
    let view = st.domain.node_dispatch(&cx.ws, &cx.me, &node_id).await?;
    Ok(Json(view).into_response())
}

/// Binds or unbinds `bot_id` to `node_id` for dispatch, checking eligibility and owner role.
pub async fn set_node_bot_binding(
    State(st): State<AppState>,
    Extension(cx): Extension<Ctx>,
    Path((node_id, bot_id)): Path<(String, String)>,
    Json(body): Json<SetNodeBotBinding>,
) -> ApiResult {
    let s = required_store(&st)?;
    if !s.read(|c| is_owner(c, &cx.ws, &cx.me)).map_err(error)? {
        return Err(ApiError::Json(
            403,
            steve_i18n::t!("hub.dispatch.owner_only"),
        ));
    }
    if !s.read(|c| is_bot(c, &cx.ws, &bot_id)).map_err(error)? {
        return Err(ApiError::not_found(steve_i18n::t!(
            "hub.dispatch.not_found"
        )));
    }
    let eligibility = st.domain.node_dispatch(&cx.ws, &cx.me, &node_id).await?;
    let entry = eligibility
        .bots
        .iter()
        .find(|b| b.bot_id == bot_id)
        .ok_or_else(|| ApiError::not_found(steve_i18n::t!("hub.dispatch.not_found")))?;
    if body.bound && !entry.eligible {
        return Err(ApiError::Json(
            409,
            steve_i18n::t!("hub.dispatch.not_candidate"),
        ));
    }
    let bot_name = entry.name.clone();
    let s_w = s.clone();
    let nid = node_id.clone();
    let bid = bot_id.clone();
    let ws = cx.ws.clone();
    let ws_after = ws.clone();
    let me_after = cx.me.clone();
    let actor = cx.me.clone();
    let bound = body.bound;
    operate(move || {
        let result: Result<Value, DispatchWriteError> = s_w.write(|tx| {
            require_owner(tx, &cx)?;
            if bound && nid != "local" && !crate::wire::node_binding::node_takes(tx, &nid, &ws)? {
                return Err(
                    ApiError::Json(409, steve_i18n::t!("hub.dispatch.not_candidate")).into(),
                );
            }
            let mut nodes = bot_dispatch::bindings(tx, &ws, &bid)?;
            if bound {
                if !nodes.contains(&nid) {
                    nodes.push(nid.clone());
                }
            } else {
                nodes.retain(|n| n != &nid);
            }
            bot_admin::set_bindings(tx, &ws, &bid, &nodes)?;
            audit(tx, &cx, "bot.nodes", &bid, &json!({ "nodes": nodes }))?;
            steve_store::nodes::append_maintenance_log(
                tx,
                steve_store::nodes::NewMaintenanceLog {
                    at: crate::nodes::now(),
                    node_id: &nid,
                    actor: &actor,
                    category: MaintenanceLogCategory::Dispatch.as_str(),
                    action: if bound { "bind_bot" } else { "unbind_bot" },
                    target: Some(&bid),
                    outcome: MaintenanceLogOutcome::Succeeded.as_str(),
                    summary: &if bound {
                        format!("bound {bot_name} to {nid}")
                    } else {
                        format!("unbound {bot_name} from {nid}")
                    },
                    detail: None,
                },
            )?;
            tx.emit(steve_types::DomainEvent::from(
                steve_types::ConfigEvent::Bot {
                    ws: ws.clone().into(),
                    id: steve_types::BotId::from(bid),
                },
            ));
            Ok(json!({ "ok": true }))
        });
        result.map_err(Into::into)
    })
    .await?;

    st.node_harnesses.invalidate(&node_id);
    ::metrics::counter!(
        "steve_hub_node_dispatch_bindings_total",
        "outcome" => if bound { "bound" } else { "unbound" }
    )
    .increment(1);
    let updated = st
        .domain
        .node_dispatch(&ws_after, &me_after, &node_id)
        .await?;
    Ok(Json(updated).into_response())
}

/// Routes mounted behind the shared API login and body-limit layers.
pub(crate) fn routes() -> axum::Router<super::AppState> {
    use super::*;
    Router::new()
        .route(
            "/bot-proposals/{id}/confirm",
            post(bot_dispatch::confirm_proposal),
        )
        .route(
            "/bot-teams",
            get(bot_dispatch::list).post(bot_dispatch::create),
        )
        .route("/bot-teams/default", put(bot_dispatch::set_default))
        .route("/bot-teams/{id}", put(bot_dispatch::update))
        .route("/dispatch-nodes", get(bot_dispatch::dispatch_nodes))
        .route(
            "/bots/{id}/execution-nodes",
            get(bot_dispatch::candidates).put(bot_dispatch::set_bindings),
        )
        .route("/nodes/{id}/dispatch", get(bot_dispatch::node_dispatch))
        .route(
            "/nodes/{id}/bots/{bot_id}",
            put(bot_dispatch::set_node_bot_binding),
        )
}
