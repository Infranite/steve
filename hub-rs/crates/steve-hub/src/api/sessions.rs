//! `/api/sessions*`, `/api/local-sessions*`.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::response::IntoResponse;
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::{Value, json};
use steve_store::{StoreError, Views};

use super::{
    ApiResult, AppState, Ctx, Noun, blocking, check_file_ids, check_len, json_body, objs, ok,
    ok_true, own, sess_out,
};
use crate::error::ApiError;
use crate::wire::store::Obj;

#[derive(Clone, Copy, Deserialize, serde::Serialize)]
enum MessageMode {
    #[serde(rename = "steer")]
    Steer,
    #[serde(rename = "queue")]
    Queue,
}

impl MessageMode {
    fn wire(self) -> &'static str {
        match self {
            MessageMode::Steer => "steer",
            MessageMode::Queue => "queue",
        }
    }
}

#[derive(Deserialize)]
struct MessageBody {
    text: String,
    mode: Option<MessageMode>,
    files: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct PatchBody {
    title: String,
}

#[derive(Deserialize)]
struct ForkBody {
    seq: f64,
    #[serde(default)]
    goal: String,
    #[serde(default, rename = "asSession")]
    as_session: bool,
}

#[derive(Deserialize)]
struct LinkBody {
    item: String,
}

#[derive(Deserialize)]
struct TextBody {
    text: String,
}

#[derive(Deserialize)]
struct ImportBody {
    keys: Vec<String>,
}

async fn own_session(st: &AppState, ws: &str, id: &str) -> Result<Obj, ApiError> {
    let (id, ws) = (id.to_string(), ws.to_string());
    st.read(move |r| Ok(own(r.session_get(&id)?, &ws, Noun::Session)?))
        .await
}

pub async fn search(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    let q = q.get("q").cloned().unwrap_or_default();
    st.read(move |r| ok(json!(r.sessions_search(&c.ws, &q)?)))
        .await
}

pub async fn get_one(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    let d = st.domain.clone();
    st.read(move |r| {
        let s = own(r.session_get(&id)?, &c.ws, Noun::Session)?;
        ok(Value::Object(sess_out(r, d.as_ref(), s)?))
    })
    .await
}

#[derive(Deserialize)]
pub struct TranscriptQuery {
    before: Option<i64>,
    after: Option<i64>,
    through: Option<i64>,
    align: Option<String>,
    limit: Option<u32>,
}

#[derive(Deserialize)]
pub struct MarksQuery {
    every: Option<usize>,
}

async fn transcript_read<T: Send + 'static>(
    st: AppState,
    c: Ctx,
    id: String,
    read: impl FnOnce(
        &mut steve_store::views::Transcript<'_, steve_store::R<'_>>,
        &str,
    ) -> steve_store::Result<T>
    + Send
    + 'static,
) -> Result<T, ApiError> {
    let store = super::views::store(&st)?;
    blocking(move || {
        store
            .read(|r| {
                let mut transcript = r.transcript();
                if !transcript.exists(&c.ws, &id)? {
                    return Ok(None);
                }
                read(&mut transcript, &id).map(Some)
            })
            .map_err(|e: StoreError| ApiError::internal(e.to_string()))?
            .ok_or_else(|| ApiError::Json(404, Noun::Session.missing()))
    })
    .await
}

pub async fn events(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    Query(q): Query<TranscriptQuery>,
) -> ApiResult {
    if q.after.is_some() && (q.before.is_some() || q.align.is_some())
        || q.after.is_none() && q.through.is_some()
        || q.align.as_deref().is_some_and(|align| align != "turn")
    {
        return Err(ApiError::bad_request("invalid transcript cursor"));
    }
    let limit = q.limit.unwrap_or(400).clamp(1, 1000);
    // Translate inside the blocking task, where the request's locale is carried.
    let page = transcript_read(st, c, id, move |transcript, id| {
        let mut page = match q.after {
            Some(after) => transcript.after(id, after, q.through, limit)?,
            None => transcript.before(id, q.before, limit)?,
        };
        for event in &mut page.events {
            system_shown(&event.kind, &mut event.data);
            event.data = super::slim::ev_out(&event.kind, std::mem::take(&mut event.data));
        }
        Ok(page)
    })
    .await?;
    crate::metrics::once!(histogram "steve_transcript_page_events")
        .record(page.events.len() as f64);
    Ok(Json(page).into_response())
}

pub async fn marks(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    Query(q): Query<MarksQuery>,
) -> ApiResult {
    let every = q.every.unwrap_or(1000).clamp(1, 5000);
    let marks =
        transcript_read(st, c, id, move |transcript, id| transcript.marks(id, every)).await?;
    Ok(Json(marks).into_response())
}

/// A system event written by the Hub (a parked message or protocol sync): render its `text` in
/// the request's language.
pub(crate) fn system_shown(kind: &str, data: &mut Value) -> bool {
    if kind != "system" {
        return false;
    }
    let text = if data.get("parked") == Some(&Value::Bool(true)) {
        steve_i18n::t!("hub.session.node_parked")
    } else if data.get("steve_protocol_hash").is_some() {
        steve_i18n::t!("hub.session.protocol_updated")
    } else {
        return false;
    };
    data["text"] = Value::String(text);
    true
}

pub async fn message(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    let s = own_session(&st, &c.ws, &id).await?;
    if crate::js::truthy(s.get("readonly")) {
        return Err(ApiError::bad_request(steve_i18n::t!(
            "hub.session.imported_readonly"
        )));
    }
    let req: MessageBody = json_body(&b)?;
    if req.text.is_empty() {
        return Err(ApiError::Invalid(vec!["text".into()]));
    }
    check_file_ids(&req.files)?;
    let mode = req.mode.unwrap_or(MessageMode::Queue).wire();
    let refs = super::files::refs(&st, &c.ws, req.files).await?;
    ok(json!({ "result": st.domain.session_message(&id, &req.text, mode, refs, &c.me).await? }))
}

pub async fn cancel(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    own_session(&st, &c.ws, &id).await?;
    ok(json!({ "ok": st.domain.cancel(&id).await? }))
}

/// `POST /api/sessions/{id}/subtasks/{subtask_id}/cancel`: cancel one active subtask (e.g. an
/// ACP RFD child subagent) without cancelling the parent turn.
pub async fn cancel_subtask(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path((id, subtask_id)): Path<(String, String)>,
) -> ApiResult {
    own_session(&st, &c.ws, &id).await?;
    let runtime = session_node_runtime(&st, &id).await?;
    let Some(runtime) = runtime else {
        return ok(json!({ "ok": false }));
    };
    let cancelled = runtime
        .cancel_subtask(&id, &subtask_id)
        .await
        .map_err(|e| match e.code {
            steve_node_api::Code::Invalid => ApiError::bad_request(e.safe_detail),
            steve_node_api::Code::Unsupported => ApiError::Json(400, e.safe_detail),
            steve_node_api::Code::Unavailable => ApiError::Json(503, e.safe_detail),
            _ => ApiError::internal(e.safe_detail),
        })?;
    ok(json!({ "ok": cancelled }))
}

async fn session_node_runtime(
    st: &AppState,
    session_id: &str,
) -> Result<Option<std::sync::Arc<crate::wire::node_runtime::NodeRuntime>>, ApiError> {
    let node_id = if let Some(store) = st.modules.as_ref().map(|m| m.store.clone()) {
        let sid = session_id.to_string();
        blocking(move || {
            store
                .read(|r| steve_store::node_sessions::principal_state(r, &sid))
                .map(|row| row.map(|r| r.node))
                .map_err(|e| ApiError::internal(e.to_string()))
        })
        .await?
    } else {
        None
    };
    if let Some(nid) = node_id {
        if let Some(svc) = &st.nodes
            && let Some(rt) = svc.fleet.runtime_for(&nid)
        {
            return Ok(Some(rt));
        }
        if let Some(rt) = &st.node
            && rt.node_id().as_str() == nid
        {
            return Ok(Some(rt.clone()));
        }
        return Ok(None);
    }
    Ok(st.node.clone())
}

pub async fn end(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    own_session(&st, &c.ws, &id).await?;
    st.domain.end_session(&id).await?;
    ok_true()
}

/// `POST /sessions/{id}/continue`: the item goes on in a new session (U10).
pub async fn continue_new(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    own_session(&st, &c.ws, &id).await?;
    let ns = st.domain.continue_in_new_session(&id, &c.me).await?;
    ok(json!({ "session": ns }))
}

/// `POST /sessions/{id}/handoff`: hand off an item session to a fresh session (same or different
/// Bot, harness, and/or model) carrying deterministic working memory through W3.1 placement.
pub async fn handoff(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    own_session(&st, &c.ws, &id).await?;
    let target = super::items::parse_handoff_body(&b)?;
    ok(st.domain.handoff_session(&id, target, &c.me).await?)
}

pub async fn patch_one(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    own_session(&st, &c.ws, &id).await?;
    let req: PatchBody = json_body(&b)?;
    if !check_len(&req.title, 1, 80) {
        return Err(ApiError::Invalid(vec!["title".into()]));
    }
    st.write(move |r| {
        let mut p = Obj::new();
        p.insert("title".into(), json!(req.title));
        r.session_patch(&id, &p)?;
        ok_true()
    })
    .await
}

pub async fn delete_one(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    st.write(move |r| {
        own(r.session_get(&id)?, &c.ws, Noun::Session)?;
        crate::system::remove_imported(r, &id)?;
        ok_true()
    })
    .await
}

pub async fn fork(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    own_session(&st, &c.ws, &id).await?;
    let req: ForkBody = json_body(&b)?;
    ok(Value::Object(
        st.domain
            .fork(&c.ws, &id, req.seq, &req.goal, req.as_session, &c.me)
            .await?,
    ))
}

pub async fn link(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    own_session(&st, &c.ws, &id).await?;
    let req: LinkBody = json_body(&b)?;
    st.write(move |r| {
        let iid =
            r.raw_store()
                .write::<_, ApiError>(|w| {
                    match steve_store::link_session_to_item_in(w, &c.ws, &id, &req.item)? {
                        Ok(iid) => Ok(iid),
                        Err(steve_store::SessionLinkRefusal::SessionNotFound) => {
                            Err(ApiError::not_found(Noun::Session.missing()))
                        }
                        Err(steve_store::SessionLinkRefusal::ItemNotFound) => {
                            Err(ApiError::not_found(Noun::Item.missing()))
                        }
                        Err(steve_store::SessionLinkRefusal::AlreadyBound) => Err(ApiError::Json(
                            409,
                            steve_i18n::t!("hub.session.link_already_bound"),
                        )),
                        Err(steve_store::SessionLinkRefusal::Ended) => Err(ApiError::Json(
                            409,
                            steve_i18n::t!("hub.session.link_ended"),
                        )),
                        Err(steve_store::SessionLinkRefusal::Readonly) => Err(ApiError::Json(
                            409,
                            steve_i18n::t!("hub.session.imported_readonly"),
                        )),
                        Err(steve_store::SessionLinkRefusal::ItemNotTask) => Err(ApiError::Json(
                            409,
                            steve_i18n::t!("hub.session.link_item_not_task"),
                        )),
                        Err(steve_store::SessionLinkRefusal::ItemClosed) => Err(ApiError::Json(
                            409,
                            steve_i18n::t!("hub.item_gate.item_closed"),
                        )),
                        Err(steve_store::SessionLinkRefusal::ItemClosing) => Err(ApiError::Json(
                            409,
                            steve_i18n::t!("hub.item_gate.item_closing"),
                        )),
                    }
                })?;
        super::items::add_coded_timeline(
            r,
            &iid,
            &c.me,
            "session",
            Some(&id),
            "hub.session.linked_existing",
            &json!({}),
        )?;
        ok_true()
    })
    .await
}

/// `GET /api/sessions/:id/queued`: the rows waiting for the session's next turn, in order.
pub async fn queued_list(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    own_session(&st, &c.ws, &id).await?;
    st.read(move |r| ok(objs(r.queued_list(&id)?))).await
}

/// `PATCH /api/sessions/:id/queued/:qid {text}` → the row after.
pub async fn queued_edit(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path((id, qid)): Path<(String, String)>,
    b: Bytes,
) -> ApiResult {
    own_session(&st, &c.ws, &id).await?;
    let req: TextBody = json_body(&b)?;
    let text = req.text.trim().to_string();
    if text.is_empty() {
        return Err(ApiError::Invalid(vec!["text".into()]));
    }
    ok(json!(st.domain.queued_edit(&id, &qid, &text, &c.me).await?))
}

/// `DELETE /api/sessions/:id/queued/:qid` → the row as it was (the composer takes it back).
pub async fn queued_remove(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path((id, qid)): Path<(String, String)>,
) -> ApiResult {
    own_session(&st, &c.ws, &id).await?;
    ok(json!(st.domain.queued_remove(&id, &qid, &c.me).await?))
}

/// `POST /api/sessions/:id/queued/:qid/send-now` → `{result: interrupted | sent | waiting, reason?}`.
pub async fn queued_send_now(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path((id, qid)): Path<(String, String)>,
) -> ApiResult {
    let s = own_session(&st, &c.ws, &id).await?;
    if crate::js::truthy(s.get("readonly")) {
        return Err(ApiError::bad_request(steve_i18n::t!(
            "hub.session.imported_readonly"
        )));
    }
    ok(json!(st.domain.queued_send_now(&id, &qid).await?))
}

/// `GET /api/sessions/:id/resume`: the harness's own session id, the command that resumes it there, the
/// working directory, and whether the harness's transcript of that id is on this machine.
pub async fn resume(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    let s = own_session(&st, &c.ws, &id).await?;
    let homes = crate::resume::Homes::of(&st.cfg);
    let is_owner = super::is_hub_admin(&c);
    let session_state = if let Some(store) = st.modules.as_ref().map(|m| m.store.clone()) {
        let sid = id.clone();
        let data_dir = st.cfg.data_dir.clone();
        blocking(move || {
            let row = store
                .read(|r| steve_store::node_sessions::principal_state(r, &sid))
                .ok()
                .flatten();
            Ok(match row {
                Some(ref row) if row.node != "local" => crate::resume::SessionState::RemoteNode,
                Some(steve_store::node_sessions::PrincipalState {
                    state_dir: Some(dir),
                    ..
                }) if !dir.trim().is_empty() => crate::resume::SessionState::IsolatedLocal {
                    harness_dir: data_dir
                        .join("node")
                        .join("state")
                        .join(dir)
                        .join("harness"),
                    expose_path: is_owner,
                },
                _ => crate::resume::SessionState::AmbientLocal,
            })
        })
        .await?
    } else {
        crate::resume::SessionState::AmbientLocal
    };
    let node = st.node.as_ref().map(|n| n.node());
    let discovery: Option<&dyn steve_node_api::Discovery> =
        node.as_deref().map(|n| n as &dyn steve_node_api::Discovery);
    ok(crate::resume::info_on_state(&homes, &s, discovery, &session_state).await)
}

/// `GET /api/sessions/:id/principal-state`: the recorded Node binding and independent harness
/// state directory of `id` (`STEVE_PRINCIPAL_STATE=on`), for the instance owner only.
pub async fn principal_state(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    let s = own_session(&st, &c.ws, &id).await?;
    if !super::is_hub_admin(&c) {
        return Err(ApiError::Json(
            403,
            "Only the instance owner can inspect principal state directories.".into(),
        ));
    }
    let store = st
        .modules
        .as_ref()
        .map(|m| m.store.clone())
        .ok_or_else(|| ApiError::Json(503, "Principal state inspection unavailable.".into()))?;
    let harness = s
        .get("harness")
        .and_then(Value::as_str)
        .filter(|v| !v.trim().is_empty())
        .map(str::to_string);
    let sid = id.clone();
    let row = blocking(move || {
        store
            .read(|r| steve_store::node_sessions::principal_state(r, &sid))
            .map_err(|e| ApiError::Json(500, e.to_string()))
    })
    .await?;
    let (bound, node_id, principal, raw_state_dir) = match row {
        Some(row) => (
            true,
            Some(row.node).filter(|v| !v.trim().is_empty()),
            row.principal.filter(|v| !v.trim().is_empty()),
            row.state_dir,
        ),
        None => (false, None, None, None),
    };
    let state_dir = raw_state_dir.filter(|v| !v.trim().is_empty());
    let independent = state_dir.is_some();
    let harness_rel_dir = state_dir.as_ref().map(|dir| format!("state/{dir}/harness"));
    let local_harness_dir = match (&state_dir, node_id.as_deref()) {
        (Some(dir), Some("local")) => Some(
            st.cfg
                .data_dir
                .join("node")
                .join("state")
                .join(dir)
                .join("harness")
                .to_string_lossy()
                .into_owned(),
        ),
        _ => None,
    };
    ok(json!({
        "bound": bound,
        "session_id": id,
        "harness": harness,
        "node_id": node_id,
        "principal": principal,
        "independent": independent,
        "state_dir": state_dir,
        "harness_rel_dir": harness_rel_dir,
        "local_harness_dir": local_harness_dir,
    }))
}

/// History belongs to the jobs Node, independently of local session execution.
fn history_node(st: &AppState) -> Result<&dyn steve_node_api::Discovery, ApiError> {
    st.history
        .as_deref()
        .ok_or_else(|| ApiError::Json(503, steve_i18n::t!("hub.import.list_failed")))
}

pub async fn local(State(st): State<AppState>) -> ApiResult {
    let files = crate::system::node_candidates(history_node(&st)?, 60)
        .await
        .map_err(|e| {
            tracing::warn!("history of the local Node: {e}");
            ApiError::internal(steve_i18n::t!("hub.import.list_failed"))
        })?;
    st.read(move |r| {
        let done = r.import_keys()?;
        let out: Vec<Value> = files
            .into_iter()
            .map(|s| {
                let imported = done.contains(&s.key);
                let mut v = serde_json::to_value(&s).unwrap_or(Value::Null);
                if let Some(o) = v.as_object_mut() {
                    o.insert("imported".into(), json!(imported));
                }
                v
            })
            .collect();
        ok(Value::Array(out))
    })
    .await
}

pub async fn import(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    let req: ImportBody = json_body(&b)?;
    if !(1..=50).contains(&req.keys.len()) {
        return Err(ApiError::Invalid(vec!["keys".into()]));
    }
    let keys = req.keys;
    let bus = st.bus.clone();
    // Node file reads happen outside the core lock, and only for its discovery keys.
    let prepared = crate::system::node_prepare(history_node(&st)?, &keys).await;
    st.write(move |r| {
        let out: Vec<Value> = prepared
            .into_iter()
            .map(
                |p| match crate::system::import_prepared(r, &bus, &c.ws, p) {
                    Ok(id) => json!(id),
                    Err(e) => json!({ "error": e.message }),
                },
            )
            .collect();
        ok(Value::Array(out))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::system_shown;
    use serde_json::json;

    #[test]
    fn protocol_sync_notice_reads_in_the_request_language() {
        let mut data = json!({"text": "已同步当前 Steve 工作协议", "steve_protocol_hash": "h"});
        assert!(steve_i18n::with(steve_i18n::EN, || system_shown(
            "system", &mut data
        )));
        assert_eq!(data["text"], "Synced the current Steve working protocol");
        assert_eq!(data["steve_protocol_hash"], "h");
    }

    /// The parked-session notice reads in the request's language.
    #[test]
    fn the_parked_notice_by_language() {
        let mut data = json!({
            "text": "This session is bound to a Node, but its Node is unavailable here. The message is queued.",
            "parked": true
        });
        steve_i18n::with(steve_i18n::EN, || system_shown("system", &mut data));
        assert!(
            data["text"]
                .as_str()
                .unwrap()
                .starts_with("This session is bound to a Node")
        );
        steve_i18n::with(steve_i18n::ZH_CN, || system_shown("system", &mut data));
        assert!(
            data["text"]
                .as_str()
                .unwrap()
                .starts_with("该会话绑定的 Node")
        );
    }
}

/// Routes mounted behind the shared API login and body-limit layers.
pub(crate) fn routes() -> axum::Router<super::AppState> {
    use super::*;
    Router::new()
        .route("/sessions/search", get(sessions::search))
        .route(
            "/sessions/{id}",
            get(sessions::get_one)
                .patch(sessions::patch_one)
                .delete(sessions::delete_one),
        )
        .route("/sessions/{id}/events", get(sessions::events))
        .route("/sessions/{id}/events/marks", get(sessions::marks))
        .route("/sessions/{id}/messages", post(sessions::message))
        .route("/sessions/{id}/cancel", post(sessions::cancel))
        .route(
            "/sessions/{id}/subtasks/{subtask_id}/cancel",
            post(sessions::cancel_subtask),
        )
        .route("/sessions/{id}/end", post(sessions::end))
        .route("/sessions/{id}/continue", post(sessions::continue_new))
        .route("/sessions/{id}/handoff", post(sessions::handoff))
        .route("/sessions/{id}/fork", post(sessions::fork))
        .route("/sessions/{id}/link", post(sessions::link))
        .route("/sessions/{id}/queued", get(sessions::queued_list))
        .route("/sessions/{id}/resume", get(sessions::resume))
        .route(
            "/sessions/{id}/principal-state",
            get(sessions::principal_state),
        )
        .route(
            "/sessions/{id}/queued/{qid}",
            patch(sessions::queued_edit).delete(sessions::queued_remove),
        )
        .route(
            "/sessions/{id}/queued/{qid}/send-now",
            post(sessions::queued_send_now),
        )
        .route("/local-sessions", get(sessions::local))
        .route("/local-sessions/import", post(sessions::import))
}
