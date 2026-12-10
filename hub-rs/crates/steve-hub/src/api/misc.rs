//! Session/bootstrap, workspaces, conversation, decisions, tags, settings, config drafts, devices.

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use serde_json::{Value, json};

use super::{
    ApiResult, AppState, Ctx, Noun, Patch, body, check_file_ids, check_len, from_body, json_body,
    objs, ok, ok_true, opt_obj, own, set_cookie, str_of,
};
use crate::error::ApiError;
use crate::wire::core::Tier;
use crate::wire::store::Obj;

fn valid_ws_prefix(s: &str) -> bool {
    (1..=6).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_uppercase())
}

#[derive(serde::Deserialize)]
struct WorkspaceBody {
    name: Option<String>,
    description: Option<String>,
    item_prefix: Option<String>,
}

/// Maximum character length allowed in a structured `ThreadRef::Item.id`.
const MAX_THREAD_REF_ID_LEN: usize = 80;
/// Maximum character length allowed in structured `ThreadRef` display `title` / `why` fields.
const MAX_THREAD_REF_TEXT_LEN: usize = 200;

#[derive(serde::Deserialize)]
struct SayBody {
    text: String,
    files: Option<Vec<String>>,
    mentions: Option<Value>,
    item: Option<String>,
    reply_to: Option<String>,
    #[serde(default)]
    refs: Vec<steve_types::ThreadRef>,
    client_id: Option<String>,
}

#[derive(serde::Deserialize)]
struct TextBody {
    text: String,
}

#[derive(serde::Deserialize)]
struct ReadBody {
    at: Option<i64>,
}

#[derive(serde::Deserialize)]
struct RerouteBody {
    to: String,
}

#[derive(serde::Deserialize)]
struct RouteActionBody {
    item_id: String,
    action: steve_types::ThreadRouteAction,
}

#[derive(serde::Deserialize)]
struct OfferItemBody {
    offer_id: String,
    #[serde(default)]
    bot: Option<String>,
    #[serde(default)]
    node: Patch<String>,
    #[serde(default)]
    node_tags: Option<Vec<String>>,
    #[serde(default)]
    project: Patch<String>,
}

#[derive(serde::Deserialize)]
struct OfferBody {
    #[serde(default)]
    take: bool,
    #[serde(default)]
    park: bool,
    #[serde(default)]
    why_parked: Option<String>,
    #[serde(default)]
    offer_id: Option<String>,
    #[serde(default)]
    bot: Option<String>,
    #[serde(default)]
    node: Patch<String>,
    #[serde(default)]
    node_tags: Option<Vec<String>>,
    #[serde(default)]
    project: Patch<String>,
    #[serde(default)]
    items: Vec<OfferItemBody>,
}

#[derive(serde::Deserialize)]
struct A2uiBody {
    block: String,
    #[serde(rename = "surfaceId")]
    surface_id: String,
    #[serde(rename = "sourceComponentId")]
    source_component_id: String,
    name: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    timestamp: String,
    context: Option<Value>,
    data: Option<Value>,
}

#[derive(serde::Deserialize)]
struct FollowBody {
    follow: bool,
}

#[derive(serde::Deserialize)]
struct ResolveBody {
    revision: Option<i64>,
    choice: String,
    #[serde(default)]
    text: String,
}

#[derive(serde::Deserialize, serde::Serialize)]
enum TagCat {
    #[serde(rename = "project")]
    Project,
    #[serde(rename = "kind")]
    Kind,
    #[serde(rename = "domain")]
    Domain,
    #[serde(rename = "client")]
    Client,
    #[serde(rename = "topic")]
    Topic,
}

#[derive(serde::Deserialize)]
struct TagBody {
    name: Option<String>,
    cat: Option<TagCat>,
    description: Option<String>,
}

#[derive(serde::Deserialize)]
struct MergeBody {
    into: String,
}

#[derive(serde::Deserialize)]
struct ConfigTargetIn {
    kind: String,
    id: Option<String>,
    field: Option<String>,
    base: Option<String>,
}

#[derive(serde::Deserialize)]
struct ConfigDraftBody {
    target: ConfigTargetIn,
    text: String,
}

#[derive(serde::Deserialize, serde::Serialize)]
enum DeviceStatus {
    #[serde(rename = "active")]
    Normal,
    #[serde(rename = "paused")]
    Paused,
}

#[derive(serde::Deserialize)]
struct DevicePatchBody {
    name: Option<String>,
    status: Option<DeviceStatus>,
    max_sessions: Option<i64>,
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub(crate) use crate::js::num_value as js_num;

pub async fn me(State(st): State<AppState>, Extension(c): Extension<Ctx>) -> ApiResult {
    me_with_build(st, c, crate::build_commit(), crate::build_channel()).await
}

async fn me_with_build(
    st: AppState,
    c: Ctx,
    build_commit: Option<&str>,
    build_channel: Option<&str>,
) -> ApiResult {
    let version = st.cfg.version.clone();
    let web_version = crate::web::web_version(&st.cfg);
    let build_commit = crate::normalize_build_value(build_commit).map(str::to_owned);
    let build_channel = crate::normalize_build_value(build_channel).map(str::to_owned);
    st.read(move |r| {
        let ws = super::workspaces_out(r.workspaces_of_user(&c.me)?);
        let person = r.member_identity(&c.ws, &c.me)?;
        let timezone = r.user_timezone(&c.me)?;
        let mut user = c.user;
        if let Some(ref p) = person {
            user.insert("login".into(), json!(p.login));
            user.insert("name".into(), json!(p.name));
            if let Some(ref pid) = p.party_id {
                user.insert("party_id".into(), json!(pid));
            }
            user.insert(
                "avatar".into(),
                serde_json::to_value(&p.avatar).unwrap_or(Value::Null),
            );
            if let Some(ref sub) = p.subtitle {
                user.insert("subtitle".into(), json!(sub));
            }
        }
        let mut body = json!({
            "user": user,
            "person": person,
            "timezone": timezone,
            "version": version,
            "web_version": web_version,
            "build_commit": build_commit,
            "workspaces": objs(ws),
            "workspace": c.ws,
            "client": c.client
        });
        if let Some(channel) = build_channel {
            body.as_object_mut()
                .expect("me response is a JSON object")
                .insert("build_channel".into(), json!(channel));
        }
        ok(body)
    })
    .await
}

pub async fn me_timezone_get(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
) -> ApiResult {
    let tz = st.read(move |r| Ok(r.user_timezone(&c.me)?)).await?;
    ok(serde_json::to_value(tz).map_err(|e| ApiError::internal(e.to_string()))?)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetUserTimezoneBody {
    timezone: Option<String>,
}

/// `PUT /api/me/timezone {"timezone": "Asia/Shanghai" | null}`: single canonical place to update
/// the signed-in user's time zone (`null` follows the Hub host machine time zone).
pub async fn me_timezone_put(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    let req: SetUserTimezoneBody =
        serde_json::from_slice(&b).map_err(|_| ApiError::Invalid(vec!["timezone".into()]))?;
    let canonical = match req.timezone {
        None => None,
        Some(raw) => Some(
            steve_runtime::tz::canonical_iana(&raw)
                .map_err(|_| ApiError::Invalid(vec!["timezone".into()]))?
                .to_string(),
        ),
    };
    let mode_label = if canonical.is_some() { "user" } else { "hub" };
    let tz = st
        .write(move |r| Ok(r.set_user_timezone(&c.ws, &c.me, canonical.as_deref())?))
        .await?;
    metrics::counter!("steve_user_timezone_updates_total", "source" => mode_label).increment(1);
    ok(serde_json::to_value(tz).map_err(|e| ApiError::internal(e.to_string()))?)
}

/// Content-derived validators keep polling cheap for unchanged resources.
fn conditional_json(headers: &HeaderMap, value: &impl serde::Serialize) -> ApiResult {
    use std::hash::{DefaultHasher, Hash, Hasher};

    let body = serde_json::to_vec(value).map_err(|e| ApiError::internal(e.to_string()))?;
    let mut hash = DefaultHasher::new();
    body.hash(&mut hash);
    let etag = format!("\"{:016x}\"", hash.finish());
    let cache = [
        (header::ETAG, etag.clone()),
        (header::CACHE_CONTROL, "private, no-cache".into()),
    ];
    if headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|v| v.as_bytes() == etag.as_bytes())
    {
        return Ok((StatusCode::NOT_MODIFIED, cache).into_response());
    }
    Ok((cache, [(header::CONTENT_TYPE, "application/json")], body).into_response())
}

fn update(st: &AppState, owner: bool) -> Option<UpdateNotice> {
    crate::upgrades::available(&st.cfg).map(|version| UpdateNotice { version, owner })
}

#[derive(serde::Serialize)]
struct UpdateNotice {
    version: String,
    owner: bool,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Shell {
    version: String,
    #[serde(rename = "web_version")]
    web_version: String,
    #[serde(rename = "build_commit")]
    build_commit: Option<String>,
    #[serde(rename = "build_channel", skip_serializing_if = "Option::is_none")]
    build_channel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    update: Option<UpdateNotice>,
    owner: bool,
    me: Option<steve_types::MemberIdentity>,
    timezone: steve_types::UserTimezone,
    members: Vec<steve_types::MemberIdentity>,
    workspace: Option<Obj>,
    workspaces: Vec<Obj>,
    bots: Vec<Obj>,
    all_bots: Vec<Value>,
    projects: Vec<Obj>,
    tags: Vec<Obj>,
    settings: Obj,
    harness_names: std::collections::BTreeMap<String, String>,
    modules: steve_types::integrations::OptionalModules,
    notify_seen: i64,
    dismissed_alerts: Vec<String>,
}

/// Workspace configuration and the shell's navigation catalogue.
pub async fn shell(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    headers: HeaderMap,
) -> ApiResult {
    shell_with_build(
        st,
        c,
        headers,
        crate::build_commit(),
        crate::build_channel(),
    )
    .await
}

async fn shell_with_build(
    st: AppState,
    c: Ctx,
    headers: HeaderMap,
    build_commit: Option<&str>,
    build_channel: Option<&str>,
) -> ApiResult {
    let owner = super::is_hub_admin(&c);
    let update = update(&st, owner);
    let version = st.cfg.version.clone();
    let web_version = crate::web::web_version(&st.cfg);
    let build_commit = crate::normalize_build_value(build_commit).map(str::to_owned);
    let build_channel = crate::normalize_build_value(build_channel).map(str::to_owned);
    let modules = st.optional_modules;
    let harness_names = st
        .cfg
        .harness_ids()
        .into_iter()
        .map(|id| {
            let spec = crate::harnesses::adapter_spec(&id, st.cfg.declared_adapters.get(&id));
            (id, spec.name)
        })
        .collect();
    let is_en = steve_i18n::current() == steve_i18n::EN;
    st.read(move |r| {
        let ws = &c.ws;
        let mut workspace = r.workspace_get(ws)?;
        if let Some(w) = workspace.as_mut() {
            steve_store::seeded::show(w, steve_store::seeded::WORKSPACE, is_en);
        }
        let my_workspaces = r.workspaces_of_user(&c.me)?;
        let allowed_ws: std::collections::BTreeSet<String> = my_workspaces
            .iter()
            .map(|w| str_of(w, "id"))
            .filter(|id| !id.is_empty())
            .collect();
        let (bots, all_bots) = super::bots_out(r, ws, &c.me, &allowed_ws)?;
        let mut projects = r.projects_list(ws)?;
        for p in &mut projects {
            steve_store::seeded::show(p, steve_store::seeded::PROJECT, is_en);
        }
        let mut settings: Obj = steve_types::settings::defaults()
            .map(|(k, v)| (k.into(), json!(v)))
            .collect();
        for (key, value) in r.settings_all(ws)? {
            if !steve_types::settings::is_member_scoped(&key) {
                settings.insert(key, value);
            }
        }
        let away_hours = r
            .member_away_hours(ws, &c.me)?
            .unwrap_or_else(|| steve_types::settings::AWAY_HOURS_DEFAULT.into());
        settings.insert(
            steve_types::settings::AWAY_HOURS_KEY.into(),
            json!(away_hours),
        );
        let members = r.member_identities(ws)?;
        let me = members
            .iter()
            .find(|m| m.user_id.as_str() == c.me)
            .cloned()
            .or(r.member_identity(ws, &c.me)?);
        let timezone = r.user_timezone(&c.me)?;
        conditional_json(
            &headers,
            &Shell {
                version,
                web_version,
                build_commit,
                build_channel,
                update,
                owner,
                me,
                timezone,
                members,
                workspace,
                workspaces: super::workspaces_out(my_workspaces),
                bots,
                all_bots,
                projects,
                tags: r.tags_list(ws)?,
                settings,
                harness_names,
                modules,
                notify_seen: crate::notify::seen(r, ws, &c.me)?,
                dismissed_alerts: crate::notify::dismissed(r, ws)?,
            },
        )
    })
    .await
}

#[derive(serde::Serialize)]
struct Summary {
    ws: String,
    workspace_name: String,
    version: String,
    web_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    update: Option<UpdateNotice>,
    thinking: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    live: Option<steve_types::ThreadLiveSnapshot>,
    hold: Value,
    local_node_updating: Option<steve_types::devices::LocalNodeUpdating>,
    sessions_running: usize,
    decisions_open: usize,
    devices_online: usize,
    devices_total: usize,
}

/// Current operational counts and the starting values for live conversation signals.
pub async fn summary(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    headers: HeaderMap,
) -> ApiResult {
    let owner = super::is_hub_admin(&c);
    let ws = c.ws;
    let snap = async {
        if let Some(projection) = st.projection.as_ref() {
            projection.snapshot(&ws).await.map(|s| s.views)
        } else {
            None
        }
    };
    let ws_for_read = ws.clone();
    let facts = st.read(move |r| Ok(r.summary_facts(&ws_for_read)?));
    let (snap, hold, facts) = tokio::join!(snap, st.domain.hold_status(), facts);
    let facts = facts?;
    let live = st.domain.thread_live(&ws);
    if live.is_some() {
        metrics::counter!("steve_thread_live_hydrations_total").increment(1);
    }
    let thinking = facts.pending || live.is_some() || st.domain.thread_active(&ws);
    let workspace_name = steve_store::seeded::shown(
        &facts.workspace_name,
        &[steve_store::seeded::WORKSPACE_NAME],
        steve_i18n::current() == steve_i18n::EN,
    )
    .unwrap_or(facts.workspace_name);
    let views = snap.unwrap_or_default();
    let sessions_running = views
        .session
        .unwrap_or_default()
        .iter()
        .filter(|s| s.busy || matches!(s.status.as_str(), "running" | "starting"))
        .count();
    let decisions_open = views
        .decision
        .unwrap_or_default()
        .iter()
        .filter(|d| d.status == steve_types::DecisionStatus::Open)
        .count();
    conditional_json(
        &headers,
        &Summary {
            ws,
            workspace_name,
            version: st.cfg.version.clone(),
            web_version: crate::web::web_version(&st.cfg),
            update: update(&st, owner),
            thinking,
            live,
            hold: hold?,
            local_node_updating: st.nodes.as_ref().and_then(|s| s.local_status.get()),
            sessions_running,
            decisions_open,
            devices_online: facts.devices_online,
            devices_total: facts.devices_total,
        },
    )
}

pub async fn notifications(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    headers: HeaderMap,
) -> ApiResult {
    st.read(move |r| conditional_json(&headers, &crate::notify::list(r, &c.ws, 100)?))
        .await
}

pub async fn runtimes(
    State(st): State<AppState>,
    Query(q): Query<Fresh>,
    headers: HeaderMap,
) -> ApiResult {
    conditional_json(
        &headers,
        &st.runtimes.get(q.fresh.as_deref() == Some("1")).await,
    )
}

#[derive(serde::Deserialize)]
pub struct TagQuery {
    uses: Option<String>,
}

pub async fn tags(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Query(q): Query<TagQuery>,
    headers: HeaderMap,
) -> ApiResult {
    st.read(move |r| {
        let uses = (q.uses.as_deref() == Some("1"))
            .then(|| r.tag_uses(&c.ws))
            .transpose()?;
        conditional_json(
            &headers,
            &json!({ "tags": r.tags_list(&c.ws)?, "uses": uses }),
        )
    })
    .await
}

// ── workspaces ──

/// `{name, description?, item_prefix?}`; `name` required unless `partial`.
fn workspace_in(v: &Value, partial: bool) -> Result<Obj, ApiError> {
    let req: WorkspaceBody = from_body(v.clone())?;
    let mut bad = Vec::new();
    let mut p = Obj::new();
    match req.name {
        Some(n) if check_len(&n, 1, 40) => {
            p.insert("name".into(), json!(n));
        }
        Some(_) => bad.push("name".into()),
        None if !partial => bad.push("name".into()),
        None => {}
    }
    if let Some(d) = req.description {
        if check_len(&d, 0, 400) {
            p.insert("description".into(), json!(d));
        } else {
            bad.push("description".into());
        }
    }
    if let Some(x) = req.item_prefix {
        if valid_ws_prefix(&x) {
            p.insert("item_prefix".into(), json!(x));
        } else {
            bad.push("item_prefix".into());
        }
    }
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }
    steve_store::seeded::store(&mut p, steve_store::seeded::WORKSPACE);
    Ok(p)
}

pub async fn workspace_create(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    let p = workspace_in(&body(&b)?, false)?;
    st.write(move |r| {
        let w = r.workspace_create(
            &str_of(&p, "name"),
            p.get("description").and_then(Value::as_str),
            p.get("item_prefix").and_then(Value::as_str),
            &c.me,
        )?;
        let id = str_of(&w, "id");
        let mut steve = r.bot_workspaces("steve")?;
        steve.push(id.clone());
        r.bot_set_workspaces("steve", &steve)?;
        r.audit(&c.me, "workspace.create", &id, &Value::Object(p), &id)?;
        ok(Value::Object(w))
    })
    .await
}

pub async fn workspace_patch(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    let (me, i) = (c.me.clone(), id.clone());
    if !st
        .read(move |r| Ok(r.workspace_is_member(&i, &me)?))
        .await?
    {
        return Err(ApiError::not_found(steve_i18n::t!(
            "hub.not_found.workspace"
        )));
    }
    let p = workspace_in(&body(&b)?, true)?;
    let is_en = steve_i18n::current() == steve_i18n::EN;
    st.write(move |r| {
        let mut w = r.workspace_patch(&id, &p)?;
        steve_store::seeded::show(&mut w, steve_store::seeded::WORKSPACE, is_en);
        ok(Value::Object(w))
    })
    .await
}

pub async fn workspace_switch(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
) -> ApiResult {
    let i = id.clone();
    if !st
        .read(move |r| Ok(r.workspace_is_member(&i, &c.me)?))
        .await?
    {
        return Err(ApiError::not_found(steve_i18n::t!(
            "hub.not_found.workspace"
        )));
    }
    let cookie = set_cookie(
        "steve_ws",
        &id,
        "/",
        365 * 24 * 3600,
        crate::access::secure_request(&st.cfg, &headers),
    );
    let mut res = ok_true()?;
    if let Ok(v) = cookie.parse() {
        res.headers_mut().append(header::SET_COOKIE, v);
    }
    Ok(res.into_response())
}

// ── conversation ──

pub async fn thread_say(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    let req: SayBody = json_body(&b)?;
    let mut bad = Vec::new();
    if !check_len(&req.text, 1, 20000) {
        bad.push("text".into());
    }
    if req.item.as_deref().is_some_and(|s| !check_len(s, 1, 40)) {
        bad.push("item".into());
    }
    if req
        .reply_to
        .as_deref()
        .is_some_and(|s| !check_len(s, 1, 80))
    {
        bad.push("reply_to".into());
    }
    if req.refs.len() > steve_types::MAX_THREAD_REFS
        || req.refs.iter().any(|r| match r {
            steve_types::ThreadRef::Item { id, title, why, .. } => {
                !check_len(id.as_str(), 1, MAX_THREAD_REF_ID_LEN)
                    || title
                        .as_deref()
                        .is_some_and(|s| s.chars().count() > MAX_THREAD_REF_TEXT_LEN)
                    || why
                        .as_deref()
                        .is_some_and(|s| s.chars().count() > MAX_THREAD_REF_TEXT_LEN)
            }
        })
    {
        bad.push("refs".into());
    }
    if req
        .client_id
        .as_deref()
        .is_some_and(|s| !check_len(s, 1, 80))
    {
        bad.push("client_id".into());
    }
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }
    check_file_ids(&req.files)?;
    let SayBody {
        text,
        files,
        mentions,
        item,
        reply_to,
        refs: item_refs,
        client_id,
    } = req;
    for r in &item_refs {
        let norm_id = r.item_id().trim().trim_start_matches('#').to_uppercase();
        if let Err(err) = super::items::own_item(&st, &c.ws, &norm_id).await {
            metrics::counter!("steve_thread_route_ref_rejected_total", "source" => "structured")
                .increment(1);
            return Err(err);
        }
    }
    // `@` mentions (contacts P3): checked like the module does before anything happens
    let mut checked = Vec::new();
    if let Some(ms) = mentions.filter(|v| !v.is_null()) {
        let ms: Vec<steve_modules::contacts::item_people::Mention> =
            match serde_json::from_value(ms) {
                Ok(ms) => ms,
                Err(_) => return Err(ApiError::Invalid(vec!["mentions".into()])),
            };
        if let Err(e) = steve_modules::contacts::item_people::check_mentions(&ms) {
            return Ok(e.into_response());
        }
        checked = ms;
    }
    let refs = super::files::refs(&st, &c.ws, files).await?;
    let receipt = st
        .domain
        .say_to(
            &c.ws, &c.me, &text, refs, checked, item, reply_to, item_refs, client_id,
        )
        .await?;
    ok(json!({
        "ok": true,
        "message_id": receipt.message_id,
        "duplicate": receipt.duplicate,
        "in_flight": receipt.in_flight_duplicate,
    }))
}

pub async fn thread_stop(State(st): State<AppState>, Extension(c): Extension<Ctx>) -> ApiResult {
    ok(json!({ "ok": st.domain.stop(&c.ws).await? }))
}

#[derive(serde::Deserialize)]
pub struct SearchQuery {
    q: Option<String>,
    limit: Option<i64>,
}

/// `GET /api/thread/search?q=…`: messages of the conversation that mention `q` or belong to item `q`, newest first.
pub async fn thread_search(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Query(q): Query<SearchQuery>,
) -> ApiResult {
    let text = q.q.unwrap_or_default().trim().to_string();
    if text.is_empty() || text.chars().count() > 200 {
        return Err(ApiError::Invalid(vec!["q".into()]));
    }
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    st.read(move |r| {
        let list = crate::notify::thread_search(r, &c.ws, &text, limit)?;
        ok(json!({ "messages": objs(list) }))
    })
    .await
}

/// `PATCH /api/thread/queued/:id {text}`: rewrite a message still waiting for the turn before it.
pub async fn thread_queued_edit(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    let req: TextBody = json_body(&b)?;
    if !check_len(&req.text, 1, 20000) {
        return Err(ApiError::Invalid(vec!["text".into()]));
    }
    let text = req.text.trim().to_string();
    if text.is_empty() {
        return Err(ApiError::Invalid(vec!["text".into()]));
    }
    if !st.domain.thread_queued_edit(&c.ws, &id, &text).await? {
        return Err(ApiError::Json(409, steve_i18n::t!("hub.queued.gone")));
    }
    ok_true()
}

/// `DELETE /api/thread/queued/:id` → `{text, files}`: withdraw a message still waiting for the turn
/// before it (the composer takes it back).
pub async fn thread_queued_withdraw(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    match st.domain.thread_queued_withdraw(&c.ws, &id).await? {
        Some(m) => ok(Value::Object(m)),
        None => Err(ApiError::Json(409, steve_i18n::t!("hub.queued.gone"))),
    }
}

/// Notifications: everything up to `at` (default now) counts as read.
pub async fn notifications_read(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    let req: ReadBody = json_body(&b)?;
    if req.at.is_some_and(|a| a <= 0) {
        return Err(ApiError::Invalid(vec!["at".into()]));
    }
    let now = now_ms();
    let at = req.at.map(|a| a.min(now)).unwrap_or(now);
    let bus = st.bus.clone();
    let seen = st
        .write(move |r| Ok(crate::notify::mark_seen(r, &bus, &c.ws, &c.me, at)?))
        .await?;
    metrics::counter!(
        "steve_member_settings_updates_total",
        "setting" => "notify_seen",
        "source" => "api",
    )
    .increment(1);
    ok(json!({ "seen": seen }))
}

/// Notifications: the user closes one (its id, or its line in the conversation).
pub async fn notifications_dismiss(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    st.write(move |r| {
        crate::notify::dismiss(r, &c.ws, &id)?;
        ok_true()
    })
    .await
}

pub async fn thread_promote(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    ok(Value::Object(st.domain.promote(&c.ws, &id, &c.me).await?))
}

/// A thread action's answer: the result, or `409 已经处理过了` with the result when it was handled before.
fn thread_result((o, already): (Obj, bool)) -> ApiResult {
    if already {
        let mut v = o;
        v.insert(
            "error".into(),
            json!(steve_i18n::t!("hub.thread.already_handled")),
        );
        return Ok(crate::error::json_response(409, &Value::Object(v)));
    }
    ok(Value::Object(o))
}

/// `POST /api/thread/:id/reroute {to: "inline" | "item" | "item:<ST-n>"}`.
pub async fn thread_reroute(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    let req: RerouteBody = json_body(&b)?;
    let to = req.to;
    if !check_len(&to, 1, 40)
        || !(to == "inline"
            || to == "item"
            || to.strip_prefix("item:").is_some_and(|i| !i.is_empty()))
    {
        return Err(ApiError::Invalid(vec!["to".into()]));
    }
    thread_result(st.domain.reroute(&c.ws, &id, &to, &c.me).await?)
}

/// `POST /api/thread/:id/route-action {item_id, action}`.
pub async fn thread_route_action(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    let req: RouteActionBody = json_body(&b)?;
    let item_id = req.item_id.trim();
    if !check_len(item_id, 1, MAX_THREAD_REF_ID_LEN) {
        return Err(ApiError::Invalid(vec!["item_id".into()]));
    }
    ok(json!(
        st.domain
            .thread_route_action(&c.ws, &id, item_id, req.action, &c.me)
            .await?
    ))
}

/// Maximum length of an explicit Bot identifier accepted by `POST /api/thread/:id/offer`.
const MAX_OFFER_BOT_ID_LEN: usize = 128;
/// Maximum length of an explicit Node or Project identifier accepted by `POST /api/thread/:id/offer`.
const MAX_OFFER_NODE_ID_LEN: usize = 80;
/// Maximum length of an offer id accepted by `POST /api/thread/:id/offer`.
const MAX_OFFER_ID_LEN: usize = 64;

fn validate_offer_override(
    bot: Option<String>,
    node: Patch<String>,
    node_tags: Option<Vec<String>>,
    project: Patch<String>,
) -> Result<steve_core::thread::OfferOverride, ApiError> {
    let mut bad = Vec::new();
    let bot = bot
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if bot
        .as_deref()
        .is_some_and(|b| !check_len(b, 1, MAX_OFFER_BOT_ID_LEN))
    {
        bad.push("bot".into());
    }
    let node_opt = match node.into_option() {
        None => None,
        Some(None) => Some(None),
        Some(Some(raw)) => {
            let trimmed = raw.trim().to_owned();
            if trimmed.is_empty() {
                Some(None)
            } else {
                if !check_len(&trimmed, 1, MAX_OFFER_NODE_ID_LEN) {
                    bad.push("node".into());
                }
                Some(Some(trimmed))
            }
        }
    };
    let node_tags_opt = match node_tags {
        None => None,
        Some(raw_tags) => {
            if raw_tags.len() > steve_core::gateway::MAX_NODE_TAGS_PER_ITEM {
                bad.push("node_tags".into());
                None
            } else {
                let mut parsed = Vec::with_capacity(raw_tags.len());
                for raw in &raw_tags {
                    let Some(tag) = steve_store::nodes::tag_of(raw) else {
                        bad.push("node_tags".into());
                        break;
                    };
                    if !parsed.contains(&tag) {
                        parsed.push(tag);
                    }
                }
                if parsed.len() > steve_core::gateway::MAX_NODE_TAGS_PER_ITEM {
                    bad.push("node_tags".into());
                }
                Some(parsed)
            }
        }
    };
    let project_opt = match project.into_option() {
        None => None,
        Some(None) => Some(None),
        Some(Some(raw)) => {
            let trimmed = raw.trim().to_owned();
            if trimmed.is_empty() {
                Some(None)
            } else {
                if !check_len(&trimmed, 1, MAX_OFFER_NODE_ID_LEN) {
                    bad.push("project".into());
                }
                Some(Some(trimmed))
            }
        }
    };
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }
    Ok(steve_core::thread::OfferOverride {
        bot,
        node: node_opt,
        node_tags: node_tags_opt,
        project: project_opt,
    })
}

fn collect_offer_ids(
    offer_id: Option<String>,
    items: &[OfferItemBody],
) -> Result<Vec<String>, ApiError> {
    if offer_id.is_some() && !items.is_empty() {
        return Err(ApiError::Invalid(vec!["offer_id".into(), "items".into()]));
    }
    if let Some(oid) = offer_id {
        return Ok(vec![oid]);
    }
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let mut ids = Vec::with_capacity(items.len());
    for entry in items {
        let oid = entry.offer_id.trim().to_owned();
        if !check_len(&oid, 1, MAX_OFFER_ID_LEN) {
            return Err(ApiError::Invalid(vec!["items".into()]));
        }
        ids.push(oid);
    }
    Ok(ids)
}

/// `POST /api/thread/:id/offer {take: bool, park?: bool, why_parked?, offer_id?, bot?, node?, node_tags?, project?, items?}`.
pub async fn thread_offer(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    let req: OfferBody = json_body(&b)?;
    let offer_id = req
        .offer_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if offer_id
        .as_deref()
        .is_some_and(|oid| !check_len(oid, 1, MAX_OFFER_ID_LEN))
    {
        return Err(ApiError::Invalid(vec!["offer_id".into()]));
    }
    if req.items.len() > steve_core::gateway::MAX_OFFERS_PER_REPLY {
        return Err(ApiError::Invalid(vec!["items".into()]));
    }
    if req.take && req.park {
        return Err(ApiError::Invalid(vec!["take".into(), "park".into()]));
    }
    let action = if req.park {
        if req
            .why_parked
            .as_deref()
            .is_some_and(|w| crate::api::proposals::validate_reason_bound(w).is_err())
        {
            return Err(ApiError::Invalid(vec!["why_parked".into()]));
        }
        let offer_ids = collect_offer_ids(offer_id, &req.items)?;
        steve_core::thread::OfferAction::Park {
            offer_ids,
            reason: req.why_parked,
        }
    } else if !req.take {
        let offer_ids = collect_offer_ids(offer_id, &req.items)?;
        steve_core::thread::OfferAction::Dismiss { offer_ids }
    } else if !req.items.is_empty() {
        let mut items = Vec::with_capacity(req.items.len());
        for entry in req.items {
            let oid = entry.offer_id.trim().to_owned();
            if !check_len(&oid, 1, MAX_OFFER_ID_LEN) {
                return Err(ApiError::Invalid(vec!["items".into()]));
            }
            let overrides =
                validate_offer_override(entry.bot, entry.node, entry.node_tags, entry.project)?;
            items.push(steve_core::thread::OfferBatchItem {
                offer_id: oid,
                overrides,
            });
        }
        steve_core::thread::OfferAction::TakeAll { items }
    } else {
        let overrides = validate_offer_override(req.bot, req.node, req.node_tags, req.project)?;
        steve_core::thread::OfferAction::TakeOne {
            offer_id,
            overrides,
        }
    };
    thread_result(st.domain.offer(&c.ws, &id, action, &c.me).await?)
}

/// `POST /api/thread/:id/a2ui` (ST-46): a button of an A2UI interface in Steve's reply. Answers the record
/// with `already: true` when that surface had been submitted, so a second click is harmless.
pub async fn thread_a2ui(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    let req: A2uiBody = json_body(&b)?;
    let mut bad = Vec::new();
    if !check_len(&req.block, 1, 16) {
        bad.push("block".into());
    }
    if !check_len(&req.surface_id, 1, 120) {
        bad.push("surfaceId".into());
    }
    if !check_len(&req.source_component_id, 1, 120) {
        bad.push("sourceComponentId".into());
    }
    if !check_len(&req.name, 1, 64) {
        bad.push("name".into());
    }
    if !check_len(&req.timestamp, 0, 40) {
        bad.push("timestamp".into());
    }
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }
    let action = steve_core::thread::A2uiAction {
        block: req.block,
        surface: req.surface_id,
        component: req.source_component_id,
        name: req.name,
        label: req.label,
        context: req.context.unwrap_or_else(|| json!({})),
        data: req.data.unwrap_or(Value::Null),
        timestamp: req.timestamp,
    };
    ok(Value::Object(
        st.domain.a2ui_action(&c.ws, &c.me, &id, action).await?,
    ))
}

/// `POST /api/thread/runs/:id/stop` and `DELETE /api/thread/runs/:id`: stop a research run or take
/// a queued one off the queue.
pub async fn thread_run_stop(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    ok(json!({ "ok": st.domain.stop_run(&c.ws, &id).await? }))
}

/// `PATCH /api/items/:id/thread {follow: bool}`.
pub async fn item_thread_follow(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    let req: FollowBody = json_body(&b)?;
    if !st.domain.thread_follow(&c.ws, &id, req.follow).await? {
        return Err(ApiError::not_found(Noun::Item.missing()));
    }
    ok_true()
}

// ── decisions ──

fn decision_revision(body: &Value) -> Result<Option<i64>, ApiError> {
    body.get("revision")
        .map(|revision| {
            revision
                .as_i64()
                .filter(|revision| *revision > 0)
                .ok_or_else(|| ApiError::Invalid(vec!["revision".into()]))
        })
        .transpose()
}

fn attach_decision_release_status(out: &mut Obj) {
    out.remove("release_status");
    if out.get("kind").and_then(Value::as_str) != Some("approve")
        || out.get("subject_type").and_then(Value::as_str) != Some("release")
    {
        return;
    }
    let Some(dec_id) = out.get("id").and_then(Value::as_str) else {
        return;
    };
    let Some(status) = out.get("status").and_then(Value::as_str) else {
        return;
    };
    if let Some(rel) = steve_store::views::decode_release_status(dec_id, status, out.get("result"))
        && let Ok(val) = serde_json::to_value(rel)
    {
        out.insert("release_status".into(), val);
    }
}

async fn settle_decision(
    st: &AppState,
    c: &Ctx,
    id: String,
    revision: Option<i64>,
    command: steve_core::DecisionCommand,
) -> Result<Obj, ApiError> {
    let command = match crate::wire::project_access::ProjectAccessService::from_state(st)
        .try_settle_decision(c, &id, revision, command)
        .await?
    {
        crate::wire::project_access::SettleOutcome::Handled(mut out) => {
            super::slim::strip_decision_obj_fences(&mut out);
            return Ok(out);
        }
        crate::wire::project_access::SettleOutcome::Unhandled(cmd) => cmd,
    };
    let caller = steve_modules::Caller {
        ws: c.ws.clone(),
        me: c.me.clone(),
    };
    let mut out = st
        .domain
        .settle_decision(caller, id, revision, command)
        .await?;
    attach_decision_release_status(&mut out);
    super::slim::strip_decision_obj_fences(&mut out);
    Ok(out)
}

pub async fn decision_resolve(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    let req: ResolveBody = json_body(&b)?;
    if req.revision.is_some_and(|r| r <= 0) {
        return Err(ApiError::Invalid(vec!["revision".into()]));
    }
    if let Some(done) = crate::health_watch::handle_decision_resolve(
        &st,
        &c,
        &id,
        req.revision,
        &req.choice,
        &req.text,
    )
    .await?
    {
        if let Some(revision) = done.get("revision").and_then(Value::as_i64) {
            crate::access::note_via(&st, &id, revision, &c);
        }
        return ok(Value::Object(done));
    }
    let command = steve_core::DecisionCommand::Resolve {
        choice: req.choice,
        text: req.text,
    };
    let done = settle_decision(&st, &c, id.clone(), req.revision, command).await?;
    if let Some(revision) = done.get("revision").and_then(Value::as_i64) {
        crate::access::note_via(&st, &id, revision, &c);
    }
    ok(Value::Object(done))
}

pub async fn decision_dismiss(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    let revision = if b.is_empty() {
        None
    } else {
        decision_revision(&body(&b)?)?
    };
    let d = settle_decision(&st, &c, id, revision, steve_core::DecisionCommand::Dismiss).await?;
    ok(Value::Object(d))
}

pub async fn decision_undo(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    let revision = if b.is_empty() {
        None
    } else {
        decision_revision(&body(&b)?)?
    };
    let d = settle_decision(&st, &c, id, revision, steve_core::DecisionCommand::Undo).await?;
    ok(Value::Object(d))
}

// ── tags ──

/// `TagIn` (or `TagIn.partial()`), as the parsed object with only the present keys.
fn tag_in(v: &Value, partial: bool) -> Result<Obj, ApiError> {
    let req: TagBody = from_body(v.clone())?;
    let mut bad = Vec::new();
    let mut p = Obj::new();
    match req.name {
        Some(n) if check_len(&n, 1, 20) => {
            p.insert("name".into(), json!(n));
        }
        Some(_) => bad.push("name".into()),
        None if !partial => bad.push("name".into()),
        None => {}
    }
    match req.cat {
        Some(cat) => {
            p.insert("cat".into(), json!(cat));
        }
        None if !partial => bad.push("cat".into()),
        None => {}
    }
    match req.description {
        Some(desc) if check_len(&desc, 1, 400) => {
            p.insert("description".into(), json!(desc));
        }
        Some(_) => bad.push("description".into()),
        None if !partial => bad.push("description".into()),
        None => {}
    }
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }
    Ok(p)
}

pub async fn tag_create(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    let p = tag_in(&body(&b)?, false)?;
    st.write(move |r| {
        let name = str_of(&p, "name");
        if r.tag_by_name(&c.ws, &name)?.is_some() {
            return Err(ApiError::bad_request(steve_i18n::t!("hub.tag.duplicate")));
        }
        ok(Value::Object(r.tag_create(
            &c.ws,
            &name,
            &str_of(&p, "cat"),
            &str_of(&p, "description"),
            "user",
        )?))
    })
    .await
}

pub async fn tag_patch(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    let i = id.clone();
    st.read(move |r| Ok(own(r.tag_get(&i)?, &c.ws, Noun::Tag)?))
        .await?;
    let p = tag_in(&body(&b)?, true)?;
    st.write(move |r| ok(opt_obj(r.tag_patch(&id, &p)?))).await
}

pub async fn tag_remove(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    st.write(move |r| {
        own(r.tag_get(&id)?, &c.ws, Noun::Tag)?;
        r.tag_remove(&id)?;
        ok_true()
    })
    .await
}

pub async fn tag_merge(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    let (i, ws) = (id.clone(), c.ws.clone());
    st.read(move |r| Ok(own(r.tag_get(&i)?, &ws, Noun::Tag)?))
        .await?;
    let req: MergeBody = json_body(&b)?;
    st.write(move |r| {
        own(r.tag_get(&req.into)?, &c.ws, Noun::Tag)?;
        r.tag_merge(&id, &req.into)?;
        ok_true()
    })
    .await
}

// ── settings and conversational configuration ──

pub async fn settings_schema() -> ApiResult {
    Ok((
        [(header::CONTENT_TYPE, "application/json")],
        steve_types::settings::schema_json(),
    )
        .into_response())
}

pub async fn settings_patch(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    settings_patch_with_schema(st, c, b, steve_types::settings::schema()).await
}

async fn settings_patch_with_schema(
    st: AppState,
    c: Ctx,
    b: Bytes,
    schema: &steve_types::settings::WorkspaceSettingsSchema,
) -> ApiResult {
    let Value::Object(p) = body(&b)? else {
        return Err(ApiError::Invalid(vec![String::new()]));
    };
    let owner_only_msg = if steve_core::models::touches_workspace_owner_setting_in(schema, &p) {
        let msg = steve_i18n::t!("hub.settings.owner_only");
        let (ws, me) = (c.ws.clone(), c.me.clone());
        let owner = st
            .read(move |r| {
                r.raw_store()
                    .read(|db| steve_core::models::is_workspace_owner(db, &ws, &me))
                    .map_err(|e| ApiError::internal(e.to_string()))
            })
            .await?;
        if !owner {
            metrics::counter!(
                "steve_security_refusals_total",
                "boundary" => "workspace_settings",
                "reason" => "workspace_owner_required"
            )
            .increment(1);
            return Err(ApiError::Json(403, msg));
        }
        Some(msg)
    } else {
        None
    };
    let mut workspace_values = Obj::new();
    let mut away_hours: Option<String> = None;
    for (key, val) in &p {
        let s = crate::js::string(val);
        if !schema.allowed(key, &s) {
            return Err(ApiError::bad_request(steve_i18n::t!(
                "hub.settings.bad_key",
                key = key
            )));
        }
        if schema.is_member_scoped(key) {
            match key.as_str() {
                steve_types::settings::AWAY_HOURS_KEY => away_hours = Some(s),
                _ => {
                    return Err(ApiError::bad_request(steve_i18n::t!(
                        "hub.settings.bad_key",
                        key = key
                    )));
                }
            }
        } else {
            workspace_values.insert(key.clone(), json!(s));
        }
    }
    let updated_away = away_hours.is_some();
    st.write(move |r| {
        if let Err(err) = r.patch_settings(
            &c.ws,
            &c.me,
            away_hours.as_deref(),
            &workspace_values,
            owner_only_msg.as_deref(),
        ) {
            if err.status == 403 && owner_only_msg.is_some() {
                metrics::counter!(
                    "steve_security_refusals_total",
                    "boundary" => "workspace_settings",
                    "reason" => "workspace_owner_required"
                )
                .increment(1);
            }
            return Err(err.into());
        }
        ok_true()
    })
    .await?;
    if updated_away {
        metrics::counter!(
            "steve_member_settings_updates_total",
            "setting" => "away_hours",
            "source" => "api",
        )
        .increment(1);
    }
    ok_true()
}

/// 设置 · 模型: which models each of Steve's own decisions uses, and the agent defaults.
pub async fn models_get(State(st): State<AppState>, Extension(c): Extension<Ctx>) -> ApiResult {
    ok(st.domain.models_view(&c.ws).await?)
}

async fn require_models_workspace_owner(st: &AppState, c: &Ctx) -> Result<(), ApiError> {
    let (ws, me) = (c.ws.clone(), c.me.clone());
    let owner = st
        .read(move |r| {
            r.raw_store()
                .read(|db| steve_core::models::is_workspace_owner(db, &ws, &me))
                .map_err(|e| ApiError::internal(e.to_string()))
        })
        .await?;
    if owner {
        return Ok(());
    }
    metrics::counter!(
        "steve_security_refusals_total",
        "boundary" => "models_settings",
        "reason" => "workspace_owner_required"
    )
    .increment(1);
    Err(ApiError::Json(403, steve_i18n::t!("hub.models.owner_only")))
}

/// `{"purposes": {"route": {"models": [...], "effort": "high"} | null}, "agents": {"codex": "id" | null}}`;
/// answers the new view. Takes effect on the next call.
pub async fn models_patch(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    require_models_workspace_owner(&st, &c).await?;
    let v = body(&b)?;
    let harnesses = st.domain.harnesses(false).await?;
    let values = steve_core::models::validate(&v, &harnesses).map_err(ApiError::bad_request)?;
    if !st
        .domain
        .models_write_if_owner(&c.ws, &values, &c.me)
        .await?
    {
        metrics::counter!(
            "steve_security_refusals_total",
            "boundary" => "models_settings",
            "reason" => "workspace_owner_required"
        )
        .increment(1);
        return Err(ApiError::Json(403, steve_i18n::t!("hub.models.owner_only")));
    }
    ok(st.domain.models_view(&c.ws).await?)
}

/// Save a default without needing a working model. Steve is shared across workspaces, so only
/// the instance owner can make this change; purpose overrides reset only in the current workspace.
pub async fn models_select(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    owner_or(&c, || steve_i18n::t!("hub.onboard.owner_only"))?;
    let choice: steve_core::models::SteveSelection = serde_json::from_value(body(&b)?)
        .map_err(|_| ApiError::bad_request(steve_i18n::t!("hub.models.invalid_selection")))?;
    ok(st.domain.models_select(&c.ws, &choice, &c.me).await?)
}

/// `POST /api/onboard/start`: Steve opens the first meeting in the main conversation (the tour's
/// last step, and "meet again" in the settings). Answers `{message}`, the welcome; one that is on
/// already is left alone. The instance's owner only: the meeting acts on this machine.
pub async fn onboard_start(State(st): State<AppState>, Extension(c): Extension<Ctx>) -> ApiResult {
    owner_or(&c, || steve_i18n::t!("hub.onboard.owner_only"))?;
    let message = st.domain.onboard_start(&c.ws, &c.me).await?;
    ok(json!({"ok": true, "message": message}))
}

/// `POST /api/onboard/skip`: no first meeting, or the end of the one that is on.
pub async fn onboard_skip(State(st): State<AppState>, Extension(c): Extension<Ctx>) -> ApiResult {
    owner_or(&c, || steve_i18n::t!("hub.onboard.owner_only"))?;
    st.domain.onboard_end(&c.ws, &c.me).await?;
    ok_true()
}

#[derive(serde::Deserialize)]
pub struct AuditQuery {
    before: Option<i64>,
    limit: Option<i64>,
}

/// `GET /api/audit?before=<id>&limit=<n>`: what was changed in this workspace and by whom, newest
/// first: `{entries: [{id, ts, actor, action, target, detail}], names: {id: name}, more}`. `names`
/// says what the ids in the page are called now; `before` is the id of the oldest entry already
/// shown. The instance's owner only: the trail names every member, client and token.
pub async fn audit_list(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Query(q): Query<AuditQuery>,
) -> ApiResult {
    owner_or(&c, || steve_i18n::t!("hub.audit.owner_only"))?;
    let limit = q.limit.unwrap_or(50);
    st.read(move |r| ok(r.audit_page(&c.ws, &c.me, q.before, limit)?))
        .await
}

pub async fn config_draft(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    let req: ConfigDraftBody = json_body(&b)?;
    let mut kinds = vec!["bot", "project", "settings", "models", "tags", "global"];
    if let Some(m) = &st.modules {
        kinds.extend(m.registry.target_kinds());
    }
    let mut bad = Vec::new();
    if !kinds.contains(&req.target.kind.as_str()) {
        bad.push("target.kind".into());
    }
    if req
        .target
        .field
        .as_deref()
        .is_some_and(|f| !matches!(f, "rules" | "prompt"))
    {
        bad.push("target.field".into());
    }
    if req
        .target
        .base
        .as_deref()
        .is_some_and(|base| !check_len(base, 0, 40000))
    {
        bad.push("target.base".into());
    }
    if !check_len(&req.text, 1, 4000) {
        bad.push("text".into());
    }
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }
    let mut target = Obj::new();
    let kind = req.target.kind;
    target.insert("kind".into(), json!(kind));
    if let Some(id) = req.target.id {
        target.insert("id".into(), json!(id));
    }
    if let Some(f) = req.target.field {
        target.insert("field".into(), json!(f));
    }
    if let Some(base) = req.target.base {
        target.insert("base".into(), json!(base));
    }
    let text = req.text;
    if let Some(m) = st
        .modules
        .as_ref()
        .filter(|m| m.registry.target_kinds().contains(&kind.as_str()))
    {
        let id = target.get("id").and_then(Value::as_str).map(str::to_string);
        let caller = steve_modules::Caller {
            ws: c.ws.clone(),
            me: c.me.clone(),
        };
        return Ok(
            match steve_modules::changes::draft(
                m,
                &caller,
                &kind,
                id.as_deref(),
                &text,
                Default::default(),
            )
            .await
            {
                Ok(p) => super::ok(
                    serde_json::to_value(p).map_err(|e| ApiError::internal(e.to_string()))?,
                )?,
                Err(e) => e.into_response(),
            },
        );
    }
    ok(Value::Object(
        st.domain.config_draft(&c.ws, &c.me, &target, &text).await?,
    ))
}

/// What to do with a stored module changeset.
#[derive(Clone, Copy)]
enum Act {
    Apply,
    Undo,
    Drop,
}

/// Executes apply, undo or drop against the single persisted `changesets` engine and updates
/// the card in the conversation when it succeeds.
async fn module_change(st: &AppState, c: &Ctx, id: &str, act: Act) -> ApiResult {
    let m = st
        .modules
        .clone()
        .ok_or_else(|| ApiError::internal("modules not configured"))?;
    let (caller, cid) = (
        steve_modules::Caller {
            ws: c.ws.clone(),
            me: c.me.clone(),
        },
        id.to_string(),
    );
    let r = match act {
        Act::Apply => steve_modules::changes::apply_async(&m, &caller, &cid).await,
        Act::Undo => tokio::task::spawn_blocking(steve_i18n::carry(move || {
            steve_modules::changes::undo(&m, &caller, &cid)
        }))
        .await
        .map_err(|e| ApiError::internal(format!("config change task: {e}")))?,
        Act::Drop => tokio::task::spawn_blocking(steve_i18n::carry(move || {
            steve_modules::changes::drop_draft(&m, &caller, &cid)
        }))
        .await
        .map_err(|e| ApiError::internal(format!("config change task: {e}")))?,
    };
    Ok(match r {
        Ok(v) => {
            let state = match act {
                Act::Apply => Some("applied"),
                Act::Undo => None,
                Act::Drop => Some("dropped"),
            };
            if let Err(e) = st.domain.config_mark(&c.ws, id, state).await {
                tracing::warn!("config card {id}: {e}");
            }
            crate::error::json_response(200, &v)
        }
        Err(e) => e.into_response(),
    })
}

pub async fn config_apply(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    module_change(&st, &c, &id, Act::Apply).await
}

pub async fn config_undo(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    module_change(&st, &c, &id, Act::Undo).await
}

pub async fn config_drop(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    module_change(&st, &c, &id, Act::Drop).await
}

// ── models a harness offers ──

#[derive(serde::Deserialize)]
pub struct ModelsQuery {
    harness: Option<String>,
    fresh: Option<String>,
}

/// `GET /api/system/models?harness=<adapter>[&fresh=1]`: the models the harness adapter offers
/// (what it reported, else its declared list), grouped by family, with what each ran on this
/// week. Never reads keys.
pub async fn system_models(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Query(q): Query<ModelsQuery>,
) -> ApiResult {
    let h = q
        .harness
        .unwrap_or_else(|| steve_harness_spec::DEFAULT_ADAPTER.0.into());
    let harnesses = st.domain.harnesses(q.fresh.as_deref() == Some("1")).await?;
    let list = harnesses
        .iter()
        .find(|x| x.id == h)
        .map(|x| st.catalog.list(x))
        .ok_or_else(|| {
            ApiError::bad_request(steve_i18n::t!("hub.models.no_harness", harness = h))
        })?;
    let used = st
        .domain
        .models_used(&c.ws, &h)
        .await
        .unwrap_or_else(|_| json!({}));
    ok(crate::catalog::with_usage(list, &used))
}

/// `POST /api/system/harnesses` `{id, name?, command, args?, properties?}`: declares a custom
/// harness adapter in the Hub's manifest (the instance's owner only); in force once the Hub
/// restarts, when its Node asks the adapter what it supports. Built-in harness ids and `env`
/// injection are refused.
pub async fn system_harness_add(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    instance_owner(&c)?;
    let h = crate::harnesses::parse_new_harness(body(&b)?)
        .map_err(crate::harnesses::HarnessError::into_api_error)?;
    let path = st.cfg.harness_manifest.clone();
    tokio::task::spawn_blocking(move || crate::harnesses::declare(&path, h))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .map_err(crate::harnesses::HarnessError::into_api_error)?;
    ok(json!({"saved": true, "restart": true}))
}

/// Owner-only setup of a registry id on the local Node. No package, command or destination is
/// accepted from the client. The Node journals and executes it asynchronously.
pub async fn system_harness_install(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    instance_owner(&c)?;
    if !b.is_empty() && body(&b)? != json!({}) {
        return Err(ApiError::bad_request(
            "installation takes no package, command or destination parameters",
        ));
    }
    if steve_harness_spec::components(&id).is_empty() || !st.cfg.knows_harness(&id) {
        return Err(ApiError::bad_request(
            "only registered built-in harness components can be installed",
        ));
    }
    st.runtimes.install(id).await.map_err(|e| {
        use steve_node_api::Code;
        let code = match e.code {
            Code::Forbidden => 403,
            Code::Busy | Code::Conflict => 409,
            Code::Unavailable | Code::OutcomeUnknown => 503,
            _ => 400,
        };
        ApiError::Json(code, e.safe_detail)
    })?;
    ok(json!({"accepted": true, "restart": false}))
}

/// `DELETE /api/system/harnesses/:id`: removes a custom adapter from the Hub's manifest (the
/// instance's owner only); in force once the Hub restarts. Built-in harness ids are refused.
pub async fn system_harness_remove(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    instance_owner(&c)?;
    let path = st.cfg.harness_manifest.clone();
    let removed = tokio::task::spawn_blocking(move || crate::harnesses::undeclare(&path, &id))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .map_err(crate::harnesses::HarnessError::into_api_error)?;
    ok(json!({"removed": removed, "restart": true}))
}

// ── task workspaces ──

/// Paths and sizes on this machine are the instance manager's.
fn instance_owner(c: &Ctx) -> Result<(), ApiError> {
    owner_or(c, || steve_i18n::t!("hub.workspaces.owner_only"))
}

pub(super) fn owner_or(c: &Ctx, why: impl FnOnce() -> String) -> Result<(), ApiError> {
    if super::is_hub_admin(c) {
        Ok(())
    } else {
        Err(ApiError::Json(403, why()))
    }
}

/// `GET /api/system/workspaces`: every item's worktree with its size and caches, the disk's free space and
/// thresholds, folders no item points at. Walks the worktrees: seconds for a hundred GB.
pub async fn system_workspaces(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
) -> ApiResult {
    instance_owner(&c)?;
    ok(st.domain.disk_report().await?)
}

/// `GET /api/system/workspaces/unsubmitted`: closed git items whose branch still has unpushed
/// commits (excluding branches landed on mainline or waived for the current head SHA) or whose
/// worktree still has uncommitted changes.
#[allow(clippy::result_large_err)]
pub async fn system_workspaces_unsubmitted(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
) -> ApiResult {
    instance_owner(&c)?;
    ok(st.domain.closed_unsubmitted_report().await?)
}

/// `POST /api/system/workspaces/reclaim`: one reclaim pass now (what the ten-minute watcher does).
pub async fn system_workspaces_reclaim(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
) -> ApiResult {
    instance_owner(&c)?;
    ok(st
        .domain
        .reclaim_workspaces_as(steve_core::ReclaimTrigger::Manual, &c.me)
        .await?)
}

#[derive(serde::Serialize)]
struct BackupStatus {
    settings: crate::backup::DailySettings,
    available: bool,
    database: std::path::PathBuf,
    dir: std::path::PathBuf,
    #[serde(flatten)]
    inventory: crate::backup::Inventory,
}

/// `GET /api/system/backup`: where the database and its copies are on the Hub's machine, whether the
/// daily copy is on, and the newest one.
pub async fn system_backup(State(st): State<AppState>, Extension(c): Extension<Ctx>) -> ApiResult {
    instance_owner(&c)?;
    let cfg = st.cfg.clone();
    let store = st
        .modules
        .as_ref()
        .ok_or_else(|| ApiError::internal("storage unavailable"))?
        .store
        .clone();
    let v = tokio::task::spawn_blocking(move || -> anyhow::Result<BackupStatus> {
        let settings = crate::backup::daily_settings(&store)?;
        Ok(BackupStatus {
            settings,
            available: cfg.backup && !cfg.diagnostic(),
            database: cfg.db_path(),
            dir: crate::backup::root(&cfg.home),
            inventory: crate::backup::inventory(&cfg.home),
        })
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(|e| ApiError::internal(e.to_string()))?;
    ok(serde_json::to_value(v).map_err(|e| ApiError::internal(e.to_string()))?)
}

/// Installation owner settings; stored atomically through the existing Settings repository.
pub async fn system_backup_patch(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    instance_owner(&c)?;
    let settings: crate::backup::DailySettings =
        serde_json::from_value(body(&b)?).map_err(|e| ApiError::bad_request(e.to_string()))?;
    settings
        .validate()
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let store = st
        .modules
        .as_ref()
        .ok_or_else(|| ApiError::internal("storage unavailable"))?
        .store
        .clone();
    tokio::task::spawn_blocking(move || {
        crate::backup::save_daily_settings(&store, settings, &c.me)
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(|e| ApiError::internal(e.to_string()))?;
    ok(serde_json::to_value(settings).map_err(|e| ApiError::internal(e.to_string()))?)
}

/// An owner-requested manual copy, using the same plan as daily/admin backups.
pub async fn system_backup_now(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
) -> ApiResult {
    instance_owner(&c)?;
    let cfg = st.cfg.clone();
    let manifest = tokio::task::spawn_blocking(move || {
        crate::backup::create(&cfg.home, &cfg.db_path(), crate::backup::Purpose::Manual)
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(|e| ApiError::internal(e.to_string()))?;
    ok(serde_json::to_value(manifest).map_err(|e| ApiError::internal(e.to_string()))?)
}

/// The outbox's store: only a Hub with its modules wired has one.
fn outbox_store(st: &AppState) -> Result<steve_store::Store, ApiError> {
    st.modules
        .as_ref()
        .map(|m| m.store.clone())
        .ok_or_else(|| ApiError::not_found(steve_i18n::t!("hub.outbox.none")))
}

/// `GET /api/system/outbox`: what the outbox still owes, and the dead deliveries grouped by consumer.
pub async fn system_outbox(State(st): State<AppState>, Extension(c): Extension<Ctx>) -> ApiResult {
    owner_or(&c, || steve_i18n::t!("hub.outbox.owner_only"))?;
    let store = outbox_store(&st)?;
    let (stats, dead) = tokio::task::spawn_blocking(move || {
        Ok::<_, steve_store::StoreError>((
            store.read(|r| steve_store::outbox::stats(r))?,
            store.read(|r| steve_store::outbox::dead(r))?,
        ))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(|e| ApiError::internal(e.to_string()))?;
    ok(
        json!({ "pending": stats.pending, "dead": stats.dead, "oldest": stats.oldest, "groups": dead }),
    )
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct HealthQuery {
    window: Option<String>,
}

/// `GET /api/system/health`: the Hub's health over the selected window (`15m`, `1h`, `24h`), each
/// figure with its limit, warnings, and golden-signal time series (`crate::metrics::health`).
/// The instance owner's.
pub(crate) async fn system_health(
    Extension(c): Extension<Ctx>,
    Query(query): Query<HealthQuery>,
) -> Result<axum::Json<crate::metrics::health::Health>, ApiError> {
    owner_or(&c, || steve_i18n::t!("hub.health.owner_only"))?;
    let window = match query.window.as_deref().map(str::trim) {
        None | Some("") => crate::metrics::health::HealthWindow::M15,
        Some(raw) => crate::metrics::health::HealthWindow::parse(raw)
            .ok_or_else(|| ApiError::Invalid(vec!["window".to_string()]))?,
    };
    crate::metrics::health(window)
        .map(axum::Json)
        .ok_or_else(|| ApiError::internal("metrics are not collected"))
}

/// The most samples of each kind one web report carries.
const WEB_SAMPLES: usize = 500;
const WEB_NAV_KEYS_MAX: usize = 64;
const WEB_NAV_COUNT_MAX: u32 = 10_000;
/// Maximum tracked web first-action duration (5 minutes), preventing runaway timer outliers.
const WEB_FIRST_ACTION_MAX_MS: f64 = 300_000.0;

#[derive(Debug, serde::Deserialize)]
struct WebPerfReport {
    page: Option<String>,
    long_tasks: Option<Vec<f64>>,
    interactions: Option<Vec<f64>>,
    patch_apply: Option<Vec<f64>>,
    snapshots: Option<Vec<f64>>,
    transcript_open: Option<Vec<f64>>,
    first_action_ms: Option<Vec<f64>>,
    dom_nodes: Option<u64>,
    attention_rows: Option<std::collections::BTreeMap<String, u32>>,
    nav_opens: Option<std::collections::BTreeMap<String, u32>>,
    errors: Option<std::collections::BTreeMap<String, u32>>,
    sse_reconnects: Option<std::collections::BTreeMap<String, u32>>,
}

/// Validates a web telemetry report and records it into the in-memory metrics pipeline.
/// Returns the bounded menu open counts accepted for `steve_web_nav_opens_total`.
pub(crate) fn record_web_perf(b: &Bytes) -> Result<Vec<(&'static str, u32)>, ApiError> {
    let report: WebPerfReport =
        serde_json::from_slice(b).map_err(|_| ApiError::Invalid(vec!["body".to_string()]))?;
    let seconds = |k: &str, list: Option<Vec<f64>>, max_ms: f64| -> Result<Vec<f64>, ApiError> {
        let bad = || ApiError::Invalid(vec![k.to_string()]);
        let Some(list) = list else {
            return Ok(vec![]);
        };
        if list.len() > WEB_SAMPLES {
            return Err(bad());
        }
        list.into_iter()
            .map(|ms| {
                (0.0..=max_ms)
                    .contains(&ms)
                    .then_some(ms / 1000.0)
                    .ok_or_else(bad)
            })
            .collect()
    };
    let attention_rows = report.attention_rows.unwrap_or_default();
    if attention_rows.len() > WEB_NAV_KEYS_MAX
        || attention_rows
            .values()
            .any(|&count| count > WEB_NAV_COUNT_MAX)
    {
        return Err(ApiError::Invalid(vec!["attention_rows".to_string()]));
    }
    let nav_opens = report.nav_opens.unwrap_or_default();
    if nav_opens.len() > WEB_NAV_KEYS_MAX
        || nav_opens.values().any(|&count| count > WEB_NAV_COUNT_MAX)
    {
        return Err(ApiError::Invalid(vec!["nav_opens".to_string()]));
    }
    let errors = report.errors.unwrap_or_default();
    if errors.len() > WEB_NAV_KEYS_MAX || errors.values().any(|&count| count > WEB_NAV_COUNT_MAX) {
        return Err(ApiError::Invalid(vec!["errors".to_string()]));
    }
    let sse_reconnects = report.sse_reconnects.unwrap_or_default();
    if sse_reconnects.len() > WEB_NAV_KEYS_MAX
        || sse_reconnects
            .values()
            .any(|&count| count > WEB_NAV_COUNT_MAX)
    {
        return Err(ApiError::Invalid(vec!["sse_reconnects".to_string()]));
    }
    let page = report.page.as_deref().unwrap_or("other");
    Ok(crate::metrics::web_report(
        page,
        &seconds("long_tasks", report.long_tasks, 60_000.0)?,
        &seconds("interactions", report.interactions, 60_000.0)?,
        &seconds("patch_apply", report.patch_apply, 60_000.0)?,
        &seconds("snapshots", report.snapshots, 60_000.0)?,
        &seconds("transcript_open", report.transcript_open, 60_000.0)?,
        &seconds(
            "first_action_ms",
            report.first_action_ms,
            WEB_FIRST_ACTION_MAX_MS,
        )?,
        report.dom_nodes.filter(|n| *n <= 1_000_000),
        &attention_rows,
        &nav_opens,
        &errors,
        &sse_reconnects,
    ))
}

/// `POST /api/system/web-perf` `{page?, long_tasks: [ms], interactions: [ms], patch_apply: [ms], transcript_open: [ms], nav_opens?: {item: count}}`:
/// what a signed-in web client measured since its last report (`steve_web_*`), on which page (one
/// of [`crate::metrics::WEB_PAGES`], else `other`). Each list holds at most [`WEB_SAMPLES`]
/// durations of 0 to 60 000 ms; bounded `nav_opens` are also persisted daily in `telemetry_daily`.
pub async fn system_web_perf(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    let nav_opens = record_web_perf(&b)?;
    if !nav_opens.is_empty()
        && let Some(store) = st.modules.as_ref().map(|m| m.store.clone())
    {
        let ws = c.ws;
        let at = steve_store::now();
        super::blocking(move || {
            store
                .write(|w| {
                    let tz = steve_stats::refresh::timezone(w, &ws)?;
                    let day = steve_stats::day::day(at, tz);
                    steve_store::statistics::TelemetryDaily(w).record_counts(
                        &ws,
                        &day,
                        steve_store::statistics::TelemetryMetric::WebNavOpen,
                        nav_opens
                            .iter()
                            .map(|&(item, count)| (item, i64::from(count))),
                    )
                })
                .map_err(|e| ApiError::internal(e.to_string()))
        })
        .await?;
    }
    ok_true()
}

/// `POST /api/system/outbox/revive` `{consumer?}`: the dead deliveries (of one consumer, or all) are
/// tried again, with a fresh day before they can be given up on again.
pub async fn system_outbox_revive(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    owner_or(&c, || steve_i18n::t!("hub.outbox.owner_only"))?;
    let store = outbox_store(&st)?;
    let v = if b.is_empty() { json!({}) } else { body(&b)? };
    let consumer = match v.get("consumer") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(_) => return Err(ApiError::Invalid(vec!["consumer".into()])),
    };
    let n = tokio::task::spawn_blocking(move || {
        steve_store::outbox::revive(&store, consumer.as_deref())
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(|e| ApiError::internal(e.to_string()))?;
    ok(json!({ "revived": n }))
}

// ── devices ──

#[derive(serde::Deserialize)]
pub struct Fresh {
    fresh: Option<String>,
}

fn device_connected(st: &AppState) -> bool {
    st.node.as_ref().is_some_and(|node| {
        node.connection_ready(st.nodes.as_ref().is_some_and(|s| {
            s.fleet
                .link_snapshot(crate::wire::local_service::NODE_ID)
                .linked()
        }))
    })
}

/// The stable `hub` inventory identity is registered by system::register_hub, never inferred
/// from a role/name. Remote inventory identities have no established binding contract yet.
fn device_facts(mut devices: Vec<Obj>, owner: bool, local: bool, connected: bool) -> Vec<Obj> {
    for d in &mut devices {
        let bound = str_of(d, "id") == crate::wire::workspaces::HUB_DEVICE && local;
        d.insert(
            "node_id".into(),
            if bound { json!("local") } else { Value::Null },
        );
        d.insert(
            "connected".into(),
            if bound { json!(connected) } else { Value::Null },
        );
        d.insert("can_configure".into(), json!(owner && bound));
        d.insert(
            "config_reason".into(),
            json!(if !owner {
                "owner_required"
            } else if !bound {
                "unmapped"
            } else {
                ""
            }),
        );
        d.insert(
            "eligibility".into(),
            json!({"state": "unknown", "reason": "workspace_checks_required"}),
        );
        d.insert("occupancy".into(), Value::Null);
    }
    devices
}

pub async fn devices(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    headers: HeaderMap,
) -> ApiResult {
    let local = st.node.is_some();
    let connected = device_connected(&st);
    let owner = super::is_hub_admin(&c);
    st.read(move |r| {
        conditional_json(
            &headers,
            &json!({ "devices": objs(device_facts(r.devices_list()?, owner, local, connected)) }),
        )
    })
    .await
}

pub async fn device_patch(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    owner_or(&c, || "device_owner_required".into())?;
    if id != crate::wire::workspaces::HUB_DEVICE || st.node.is_none() {
        return Err(ApiError::Json(
            409,
            "device_configuration_unsupported".into(),
        ));
    }
    let connected = device_connected(&st);
    if !connected {
        return Err(ApiError::Json(409, "device_node_disconnected".into()));
    }
    let v = body(&b)?;
    let revision = v
        .get("revision")
        .and_then(Value::as_i64)
        .filter(|r| *r >= 0)
        .ok_or_else(|| ApiError::Json(400, "device_revision_required_refresh_or_upgrade".into()))?;
    let req: DevicePatchBody = from_body(v)?;
    let mut bad = Vec::new();
    let mut p = Obj::new();
    p.insert("revision".into(), json!(revision));
    if let Some(n) = req.name {
        if check_len(&n, 1, 60) {
            p.insert("name".into(), json!(n));
        } else {
            bad.push("name".into());
        }
    }
    if let Some(s) = req.status {
        p.insert("status".into(), json!(s));
    }
    if let Some(m) = req.max_sessions {
        if (1..=steve_store::runtime::SESSIONS_MAX as i64).contains(&m) {
            if id != steve_store::runtime::HUB_DEVICE {
                return Err(ApiError::bad_request(steve_i18n::t!(
                    "hub.devices.limit_node_api"
                )));
            }
            owner_or(&c, || steve_i18n::t!("hub.devices.limit_owner_only"))?;
            p.insert("max_sessions".into(), json!(m));
        } else {
            bad.push("max_sessions".into());
        }
    }
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }
    let store = st
        .modules
        .as_ref()
        .map(|m| m.store.clone())
        .ok_or_else(|| ApiError::Json(503, "device_configuration_unavailable".into()))?;
    super::blocking(move || {
        store.write(|w| {
            // Check current ownership after taking the writer lock.
            let owner = super::is_hub_admin_in_db(w, &c.me)?;
            if !owner {
                return Err(ApiError::Json(403, "device_owner_required".into()));
            }
            let patch = serde_json::from_value::<steve_store::DevicePatch>(json!(p))
                .map_err(steve_store::StoreError::from)?;
            store.devices().patch(&id, &patch).map_err(|e| match e {
                steve_store::StoreError::Conflict(message) => ApiError::Json(409, message),
                e => e.into(),
            })?;
            // Read the receipt on this transaction's connection, before releasing the
            // lock. Both its revision and permission come from the approved write.
            let d = store
                .devices()
                .list()?
                .into_iter()
                .find(|d| d.id == id)
                .ok_or_else(|| ApiError::not_found("device_not_found"))?;
            let d = serde_json::to_value(d).map_err(steve_store::StoreError::from)?;
            let mut d = d
                .as_object()
                .cloned()
                .ok_or_else(|| ApiError::internal("invalid device"))?;
            let room = steve_store::node_write::session_room(w, steve_store::runtime::HUB_NODE)?;
            d.insert("running".into(), json!(room.running));
            d.insert("waiting".into(), json!(room.waiting));
            ok(json!({"device": device_facts(vec![d], owner, true, connected).remove(0)}))
        })
    })
    .await
}

/// gateway tiers by name, for the route modules.
pub(crate) const SMART: Tier = Tier::Smart;
pub(crate) const FAST: Tier = Tier::Fast;

/// Routes mounted behind the shared API login and body-limit layers.
pub(crate) fn routes() -> axum::Router<super::AppState> {
    use super::*;
    Router::new()
        .route("/me", get(misc::me))
        .route(
            "/me/timezone",
            get(misc::me_timezone_get).put(misc::me_timezone_put),
        )
        .route("/shell", get(misc::shell))
        .route("/summary", get(misc::summary))
        .route("/notifications", get(misc::notifications))
        .route("/runtimes", get(misc::runtimes))
        .route("/workspaces", post(misc::workspace_create))
        .route("/workspaces/{id}", patch(misc::workspace_patch))
        .route("/workspaces/{id}/switch", post(misc::workspace_switch))
        .route("/thread", post(misc::thread_say))
        .route("/thread/stop", post(misc::thread_stop))
        .route("/thread/search", get(misc::thread_search))
        .route(
            "/thread/queued/{id}",
            patch(misc::thread_queued_edit).delete(misc::thread_queued_withdraw),
        )
        .route("/notifications/read", post(misc::notifications_read))
        .route(
            "/notifications/{id}/dismiss",
            post(misc::notifications_dismiss),
        )
        .route("/thread/{id}/promote", post(misc::thread_promote))
        .route("/thread/{id}/reroute", post(misc::thread_reroute))
        .route("/thread/{id}/route-action", post(misc::thread_route_action))
        .route("/thread/{id}/offer", post(misc::thread_offer))
        .route("/thread/{id}/a2ui", post(misc::thread_a2ui))
        .route("/thread/runs/{id}/stop", post(misc::thread_run_stop))
        .route("/thread/runs/{id}", delete(misc::thread_run_stop))
        .route("/items/{id}/thread", patch(misc::item_thread_follow))
        .route("/decisions/{id}", post(misc::decision_resolve))
        .route("/decisions/{id}/dismiss", post(misc::decision_dismiss))
        .route("/decisions/{id}/undo", post(misc::decision_undo))
        .route("/tags", get(misc::tags).post(misc::tag_create))
        .route(
            "/tags/{id}",
            patch(misc::tag_patch).delete(misc::tag_remove),
        )
        .route("/tags/{id}/merge", post(misc::tag_merge))
        .route("/access", get(crate::access::overview))
        .route(
            "/access/oidc",
            get(crate::access::oidc_get)
                .put(crate::access::oidc_put)
                .delete(crate::access::oidc_delete),
        )
        .route("/access/tokens", post(crate::access::token_create))
        .route("/capabilities/steve", get(crate::caps_api::steve_h))
        .route("/access/tokens/{id}", delete(crate::access::token_revoke))
        .route("/access/clients/{id}", delete(crate::access::client_revoke))
        .route("/access/pairings", post(crate::access::pair_create))
        .route("/access/pairings/{id}", get(crate::access::pair_status))
        .route("/settings/schema", get(misc::settings_schema))
        .route(
            "/settings/models",
            get(misc::models_get).patch(misc::models_patch),
        )
        .route("/settings/models/select", post(misc::models_select))
        .route("/settings", patch(misc::settings_patch))
        .route("/onboard/start", post(misc::onboard_start))
        .route("/onboard/skip", post(misc::onboard_skip))
        .route("/audit", get(misc::audit_list))
        .route("/config/draft", post(misc::config_draft))
        .route("/config/{id}/apply", post(misc::config_apply))
        .route("/config/{id}/undo", post(misc::config_undo))
        .route("/config/{id}/drop", post(misc::config_drop))
        .route("/devices", get(misc::devices))
        .route("/vitals", get(crate::nodes::vitals::get))
        .route("/devices/{id}", patch(misc::device_patch))
        .route("/system/models", get(misc::system_models))
        .route("/system/harnesses", post(misc::system_harness_add))
        .route(
            "/system/harnesses/{id}/install",
            post(misc::system_harness_install),
        )
        .route(
            "/system/harnesses/{id}",
            delete(misc::system_harness_remove),
        )
        .route("/system/workspaces", get(misc::system_workspaces))
        .route(
            "/system/workspaces/unsubmitted",
            get(misc::system_workspaces_unsubmitted),
        )
        .route(
            "/system/workspaces/reclaim",
            post(misc::system_workspaces_reclaim),
        )
        .route(
            "/system/backup",
            get(misc::system_backup)
                .post(misc::system_backup_now)
                .patch(misc::system_backup_patch),
        )
        .route("/system/outbox", get(misc::system_outbox))
        .route("/system/outbox/revive", post(misc::system_outbox_revive))
        .route("/system/health", get(misc::system_health))
        .route("/system/web-perf", post(misc::system_web_perf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::Bus;
    use crate::config::Config;
    use crate::wire::{core::CoreDomain, store::StoreBackend};
    use std::sync::Arc;

    fn test_app_state_inner(publish_to_bus: bool) -> (tempfile::TempDir, AppState, Ctx) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_string_lossy().to_string();
        let cfg = Arc::new(
            Config::from_vars(|k: &str| match k {
                "HOME" | "STEVE_HOME" => Some(home.clone()),
                "STEVE_VERSION" => Some("0.24.2".into()),
                "STEVE_WEB_DIR" => Some(dir.path().join("web").to_string_lossy().into_owned()),
                "STEVE_VAULT_KEYSTORE" => Some("file".into()),
                "STEVE_FORBID_REAL_HOSTS" => Some("1".into()),
                "STEVE_NO_RESUME" => Some("1".into()),
                "STEVE_ADAPTER_CLAUDE" | "STEVE_ADAPTER_CODEX" => Some("unused".into()),
                _ => None,
            })
            .unwrap(),
        );
        let bus = Bus::new(Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        )));
        let store = if publish_to_bus {
            steve_store::Store::open(
                dir.path().join("steve.sqlite3"),
                crate::wire::store::BusPublisher(bus.clone()),
            )
        } else {
            steve_store::Store::open(
                dir.path().join("steve.sqlite3"),
                steve_store::FnPublisher(|_| {}),
            )
        }
        .unwrap();
        store.ensure_workspace().unwrap();
        let uid = store
            .users()
            .create("owner", "Owner", None, "owner")
            .unwrap();
        let domain = CoreDomain::for_test(&cfg, store.clone(), &bus, None);
        let st = AppState::new(cfg, StoreBackend(store), domain, bus);
        let cx = Ctx {
            user: serde_json::from_value(json!({"id": uid, "role": "owner"})).unwrap(),
            me: uid,
            ws: steve_store::WS.into(),
            client: None,
        };
        (dir, st, cx)
    }

    fn test_app_state() -> (tempfile::TempDir, AppState, Ctx) {
        test_app_state_inner(false)
    }

    async fn resp_json(resp: axum::response::Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn me_and_shell_expose_build_commit_and_channel() {
        let (_dir, st, cx) = test_app_state();
        let sha_a = "afdc761960000000000000000000000000000000";
        let sha_b = "b01dface70000000000000000000000000000000";
        let expected_commit = serde_json::to_value(crate::build_commit()).unwrap();
        let expected_channel = crate::build_channel();

        let me_default =
            resp_json(me(State(st.clone()), Extension(cx.clone())).await.unwrap()).await;
        assert_eq!(me_default["version"], "0.24.2");
        assert_eq!(me_default["build_commit"], expected_commit);
        assert_eq!(
            me_default
                .as_object()
                .unwrap()
                .get("build_channel")
                .and_then(Value::as_str),
            expected_channel
        );

        let shell_default = resp_json(
            shell(State(st.clone()), Extension(cx.clone()), HeaderMap::new())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(shell_default["version"], "0.24.2");
        assert_eq!(shell_default["build_commit"], expected_commit);
        assert_eq!(
            shell_default
                .as_object()
                .unwrap()
                .get("build_channel")
                .and_then(Value::as_str),
            expected_channel
        );

        let etag_of = |resp: &axum::response::Response| {
            resp.headers()
                .get(header::ETAG)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()
        };

        // Dev / empty / whitespace-only inputs serialize `build_commit: null`, omit `build_channel`,
        // and produce an identical `/api/shell` ETag.
        let mut dev_etags = Vec::new();
        for (commit_in, channel_in) in [
            (None, None),
            (Some(""), Some("")),
            (Some("   "), Some(" \t ")),
        ] {
            let me_v = resp_json(
                me_with_build(st.clone(), cx.clone(), commit_in, channel_in)
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(me_v["build_commit"], Value::Null);
            assert!(!me_v.as_object().unwrap().contains_key("build_channel"));

            let sh_resp = shell_with_build(
                st.clone(),
                cx.clone(),
                HeaderMap::new(),
                commit_in,
                channel_in,
            )
            .await
            .unwrap();
            dev_etags.push(etag_of(&sh_resp));
            let sh_v = resp_json(sh_resp).await;
            assert_eq!(sh_v["build_commit"], Value::Null);
            assert!(!sh_v.as_object().unwrap().contains_key("build_channel"));
        }
        assert_eq!(dev_etags[0], dev_etags[1]);
        assert_eq!(dev_etags[0], dev_etags[2]);

        // Official release: `build_commit` present, `build_channel` omitted, distinct ETag from dev.
        let me_rel = resp_json(
            me_with_build(st.clone(), cx.clone(), Some(sha_a), None)
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(me_rel["build_commit"], json!(sha_a));
        assert!(!me_rel.as_object().unwrap().contains_key("build_channel"));

        let sh_rel_resp =
            shell_with_build(st.clone(), cx.clone(), HeaderMap::new(), Some(sha_a), None)
                .await
                .unwrap();
        let etag_rel = etag_of(&sh_rel_resp);
        let sh_rel = resp_json(sh_rel_resp).await;
        assert_eq!(sh_rel["build_commit"], json!(sha_a));
        assert!(!sh_rel.as_object().unwrap().contains_key("build_channel"));
        assert_ne!(etag_rel, dev_etags[0]);

        // Pre-online with and without surrounding whitespace produces identical JSON and ETag.
        let mut pre_a_etags = Vec::new();
        for ch_in in ["pre-online", "  pre-online  "] {
            let me_pre = resp_json(
                me_with_build(st.clone(), cx.clone(), Some(sha_a), Some(ch_in))
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(me_pre["build_commit"], json!(sha_a));
            assert_eq!(me_pre["build_channel"], json!("pre-online"));

            let sh_pre_resp = shell_with_build(
                st.clone(),
                cx.clone(),
                HeaderMap::new(),
                Some(sha_a),
                Some(ch_in),
            )
            .await
            .unwrap();
            pre_a_etags.push(etag_of(&sh_pre_resp));
            let sh_pre = resp_json(sh_pre_resp).await;
            assert_eq!(sh_pre["build_commit"], json!(sha_a));
            assert_eq!(sh_pre["build_channel"], json!("pre-online"));
        }
        assert_eq!(pre_a_etags[0], pre_a_etags[1]);
        let etag_a = &pre_a_etags[0];
        assert_ne!(etag_a, &etag_rel);
        assert_ne!(etag_a, &dev_etags[0]);

        // Switching commit SHA under the same pre-online channel changes ETag.
        let sh_b_resp = shell_with_build(
            st.clone(),
            cx.clone(),
            HeaderMap::new(),
            Some(sha_b),
            Some("pre-online"),
        )
        .await
        .unwrap();
        let etag_b = etag_of(&sh_b_resp);
        let sh_b = resp_json(sh_b_resp).await;
        assert_eq!(sh_b["build_commit"], json!(sha_b));
        assert_eq!(sh_b["build_channel"], json!("pre-online"));
        assert_ne!(etag_b, *etag_a);

        // Conditional GET returns 304 for matching pre-online ETag and 200 after commit changes.
        let mut if_none_match = HeaderMap::new();
        if_none_match.insert(
            header::IF_NONE_MATCH,
            axum::http::HeaderValue::from_str(etag_a).unwrap(),
        );
        let resp_304 = shell_with_build(
            st.clone(),
            cx.clone(),
            if_none_match.clone(),
            Some(sha_a),
            Some("pre-online"),
        )
        .await
        .unwrap();
        assert_eq!(resp_304.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(etag_of(&resp_304), *etag_a);
        let body_304 = axum::body::to_bytes(resp_304.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(body_304.is_empty());

        let resp_200 = shell_with_build(
            st.clone(),
            cx.clone(),
            if_none_match,
            Some(sha_b),
            Some("pre-online"),
        )
        .await
        .unwrap();
        assert_eq!(resp_200.status(), StatusCode::OK);
        assert_eq!(etag_of(&resp_200), etag_b);
        let sh_200 = resp_json(resp_200).await;
        assert_eq!(sh_200["build_commit"], json!(sha_b));
        assert_eq!(sh_200["build_channel"], json!("pre-online"));
    }

    #[tokio::test]
    async fn away_hours_and_notify_seen_are_per_member_with_no_workspace_fallback() {
        let (_dir, st, owner_cx) = test_app_state();
        let raw_store = st.backend.raw_store();
        let member_id = raw_store
            .users()
            .create("member-sub", "Member", None, "member")
            .unwrap();
        let member_cx = Ctx {
            user: serde_json::from_value(json!({"id": member_id, "role": "member"})).unwrap(),
            me: member_id.clone(),
            ws: steve_store::WS.into(),
            client: None,
        };

        st.backend
            .notices_post(
                steve_store::WS,
                "system",
                steve_store::notify::NoticeClass::info(None),
                "Notice",
            )
            .unwrap();

        // Both members start with default awayH ("4") and independent initial notifySeen cursors.
        let sh_owner_0 = resp_json(
            shell(
                State(st.clone()),
                Extension(owner_cx.clone()),
                HeaderMap::new(),
            )
            .await
            .unwrap(),
        )
        .await;
        let sh_member_0 = resp_json(
            shell(
                State(st.clone()),
                Extension(member_cx.clone()),
                HeaderMap::new(),
            )
            .await
            .unwrap(),
        )
        .await;
        let owner_seen_0 = sh_owner_0["notifySeen"].as_i64().unwrap();
        let member_seen_0 = sh_member_0["notifySeen"].as_i64().unwrap();
        assert_eq!(sh_owner_0["settings"]["awayH"], "4");
        assert_eq!(sh_member_0["settings"]["awayH"], "4");
        assert!(owner_seen_0 >= 0);
        assert!(member_seen_0 > 0);

        // Owner sets awayH = "8"; member stays on "4".
        let resp = settings_patch(
            State(st.clone()),
            Extension(owner_cx.clone()),
            Bytes::from_static(br#"{"awayH":"8"}"#),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let sh_owner_1 = resp_json(
            shell(
                State(st.clone()),
                Extension(owner_cx.clone()),
                HeaderMap::new(),
            )
            .await
            .unwrap(),
        )
        .await;
        let sh_member_1 = resp_json(
            shell(
                State(st.clone()),
                Extension(member_cx.clone()),
                HeaderMap::new(),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(sh_owner_1["settings"]["awayH"], "8");
        assert_eq!(sh_member_1["settings"]["awayH"], "4");

        // Non-owner member sets their own awayH = "2"; succeeds and leaves owner at "8".
        let resp = settings_patch(
            State(st.clone()),
            Extension(member_cx.clone()),
            Bytes::from_static(br#"{"awayH":"2"}"#),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let sh_owner_2 = resp_json(
            shell(
                State(st.clone()),
                Extension(owner_cx.clone()),
                HeaderMap::new(),
            )
            .await
            .unwrap(),
        )
        .await;
        let sh_member_2 = resp_json(
            shell(
                State(st.clone()),
                Extension(member_cx.clone()),
                HeaderMap::new(),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(sh_owner_2["settings"]["awayH"], "8");
        assert_eq!(sh_member_2["settings"]["awayH"], "2");

        // Invalid value returns 400; mixed member + owner-only key from non-owner fails 403 atomically.
        let bad_resp = settings_patch(
            State(st.clone()),
            Extension(member_cx.clone()),
            Bytes::from_static(br#"{"awayH":"99"}"#),
        )
        .await
        .unwrap_err()
        .into_response();
        assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);

        let forbidden_resp = settings_patch(
            State(st.clone()),
            Extension(member_cx.clone()),
            Bytes::from_static(br#"{"awayH":"0","noExecutor":"steve"}"#),
        )
        .await
        .unwrap_err()
        .into_response();
        assert_eq!(forbidden_resp.status(), StatusCode::FORBIDDEN);
        let sh_member_after_err = resp_json(
            shell(
                State(st.clone()),
                Extension(member_cx.clone()),
                HeaderMap::new(),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(sh_member_after_err["settings"]["awayH"], "2");

        // Notifications read cursor: owner advances past both initial cursors; member remains unchanged.
        let base_seen = owner_seen_0.max(member_seen_0);
        for _ in 0..50 {
            if now_ms() >= base_seen + 10 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        assert!(
            now_ms() >= base_seen + 5,
            "clock did not advance past initial cursor"
        );
        let next_seen = base_seen + 5;
        let read_owner = resp_json(
            notifications_read(
                State(st.clone()),
                Extension(owner_cx.clone()),
                Bytes::from(json!({"at": next_seen}).to_string()),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(read_owner, json!({"seen": next_seen}));

        // Monotonic cursor: an older tab sending a lower timestamp never moves owner's cursor backward.
        let stale_seen = next_seen - 2;
        let stale_owner = resp_json(
            notifications_read(
                State(st.clone()),
                Extension(owner_cx.clone()),
                Bytes::from(json!({"at": stale_seen}).to_string()),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(stale_owner, json!({"seen": next_seen}));

        let sh_owner_3 = resp_json(
            shell(
                State(st.clone()),
                Extension(owner_cx.clone()),
                HeaderMap::new(),
            )
            .await
            .unwrap(),
        )
        .await;
        let sh_member_3 = resp_json(
            shell(
                State(st.clone()),
                Extension(member_cx.clone()),
                HeaderMap::new(),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(sh_owner_3["notifySeen"], next_seen);
        assert_eq!(sh_member_3["notifySeen"], member_seen_0);

        // No workspace-level rows are written to `settings`; stray rows in `settings` are ignored.
        assert!(
            !raw_store
                .settings()
                .all(steve_store::WS)
                .unwrap()
                .contains_key("awayH")
        );
        assert!(
            !raw_store
                .settings()
                .all(steve_store::WS)
                .unwrap()
                .contains_key("notifySeen")
        );

        let stray: serde_json::Map<String, serde_json::Value> = serde_json::from_value(json!({
            "awayH": "0",
            "notifySeen": 9_999_999_999_999_i64,
        }))
        .unwrap();
        raw_store
            .settings()
            .set(steve_store::WS, &stray, "test")
            .unwrap();
        let sh_member_stray = resp_json(
            shell(State(st.clone()), Extension(member_cx), HeaderMap::new())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(sh_member_stray["settings"]["awayH"], "2");
        assert_eq!(sh_member_stray["notifySeen"], member_seen_0);
    }

    #[tokio::test]
    async fn settings_patch_mixed_write_rolls_back_member_setting_on_workspace_failure() {
        let (_dir, st, owner_cx) = test_app_state_inner(true);
        let raw_store = st.backend.raw_store();
        let mut commits = st.bus.commits();

        // Seed owner's initial awayH = "8".
        let seed_resp = settings_patch(
            State(st.clone()),
            Extension(owner_cx.clone()),
            Bytes::from_static(br#"{"awayH":"8"}"#),
        )
        .await
        .unwrap();
        assert_eq!(seed_resp.status(), StatusCode::OK);
        while commits.try_recv().is_ok() {}

        let audit_count = || {
            st.backend
                .audit_page(steve_store::WS, &owner_cx.me, None, 50)
                .unwrap()["entries"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["action"] == "member.settings.updated")
                .count()
        };
        let baseline_audits = audit_count();

        // Force the workspace settings write (`quiet`) to fail during mixed PATCH /api/settings.
        steve_store::testkit::install_settings_write_failure_trigger(&raw_store, "quiet").unwrap();
        let err = settings_patch(
            State(st.clone()),
            Extension(owner_cx.clone()),
            Bytes::from_static(br#"{"awayH":"0","quiet":"off"}"#),
        )
        .await
        .unwrap_err()
        .into_response();
        assert!(
            err.status().is_server_error(),
            "unexpected status {}",
            err.status()
        );
        assert_eq!(
            st.backend
                .member_away_hours(steve_store::WS, &owner_cx.me)
                .unwrap()
                .as_deref(),
            Some("8"),
            "away_hours must roll back when the workspace settings write fails"
        );
        assert_eq!(
            audit_count(),
            baseline_audits,
            "member.settings.updated audit row must roll back with the transaction"
        );
        assert!(
            !st.backend
                .settings_all(steve_store::WS)
                .unwrap()
                .contains_key("quiet")
        );
        let mut rolled_back_settings_events = 0usize;
        while let Ok(commit) = commits.try_recv() {
            for env in &commit.events {
                if matches!(
                    &env.event,
                    steve_types::BusEvent::Domain(steve_types::DomainEvent::Config(
                        steve_types::ConfigEvent::Settings { .. }
                    ))
                ) {
                    rolled_back_settings_events += 1;
                }
            }
        }
        assert_eq!(
            rolled_back_settings_events, 0,
            "failed mixed settings patch must emit zero ConfigEvent::Settings"
        );

        // Once the failure is cleared, a succeeding mixed patch writes both halves and emits once.
        steve_store::testkit::clear_settings_write_failure_trigger(&raw_store).unwrap();
        let ok_resp = settings_patch(
            State(st.clone()),
            Extension(owner_cx.clone()),
            Bytes::from_static(br#"{"awayH":"0","quiet":"off"}"#),
        )
        .await
        .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        assert_eq!(
            st.backend
                .member_away_hours(steve_store::WS, &owner_cx.me)
                .unwrap()
                .as_deref(),
            Some("0")
        );
        let invalid = settings_patch(
            State(st.clone()),
            Extension(owner_cx.clone()),
            Bytes::from_static("{\"quiet\":\"关闭\"}".as_bytes()),
        )
        .await
        .unwrap_err()
        .into_response();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

        assert_eq!(
            st.backend
                .settings_all(steve_store::WS)
                .unwrap()
                .get("quiet"),
            Some(&json!("off"))
        );
        assert_eq!(audit_count(), baseline_audits + 1);
        let mut committed_settings_events = 0usize;
        while let Ok(commit) = commits.try_recv() {
            for env in &commit.events {
                if matches!(
                    &env.event,
                    steve_types::BusEvent::Domain(steve_types::DomainEvent::Config(
                        steve_types::ConfigEvent::Settings { .. }
                    ))
                ) {
                    committed_settings_events += 1;
                }
            }
        }
        assert_eq!(
            committed_settings_events, 1,
            "mixed settings patch must emit ConfigEvent::Settings exactly once"
        );
    }

    #[tokio::test]
    async fn member_settings_rejects_non_member_and_skips_stale_notice_event() {
        let (_dir, st, owner_cx) = test_app_state_inner(true);
        let initial_seen = st
            .backend
            .member_notify_seen_at(steve_store::WS, &owner_cx.me)
            .unwrap();

        let mut rx = st.bus.tap(|e| {
            matches!(
                e,
                steve_types::BusEvent::Domain(steve_types::DomainEvent::Config(
                    steve_types::ConfigEvent::Settings { .. }
                ))
            )
        });
        // Re-submitting an equal/lower cursor does not advance and must not broadcast Settings.
        let seen = crate::notify::mark_seen(
            &st.backend,
            &st.bus,
            steve_store::WS,
            &owner_cx.me,
            initial_seen,
        )
        .unwrap();
        assert_eq!(seen, initial_seen);
        tokio::task::yield_now().await;
        assert!(
            rx.try_recv().is_err(),
            "non-advancing mark_seen must not emit Settings"
        );

        // Advancing the cursor does publish Settings.
        let higher = initial_seen + 100;
        let seen =
            crate::notify::mark_seen(&st.backend, &st.bus, steve_store::WS, &owner_cx.me, higher)
                .unwrap();
        assert_eq!(seen, higher);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv())
                .await
                .unwrap()
                .is_some()
        );

        // Missing/removed workspace membership returns 403 instead of a foreign-key 500.
        let ghost_cx = Ctx {
            user: serde_json::from_value(json!({"id": "usr_ghost", "role": "member"})).unwrap(),
            me: "usr_ghost".into(),
            ws: steve_store::WS.into(),
            client: None,
        };
        let patch_err = settings_patch(
            State(st.clone()),
            Extension(ghost_cx.clone()),
            Bytes::from_static(br#"{"awayH":"2"}"#),
        )
        .await
        .unwrap_err()
        .into_response();
        assert_eq!(patch_err.status(), StatusCode::FORBIDDEN);

        let notify_err = notifications_read(
            State(st.clone()),
            Extension(ghost_cx),
            Bytes::from(json!({ "at": higher + 1 }).to_string()),
        )
        .await
        .unwrap_err()
        .into_response();
        assert_eq!(notify_err.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn schema_editor_alone_gates_settings_patch_without_allowlists() {
        let (_dir, st, owner_cx) = test_app_state();
        let member_id = st
            .backend
            .raw_store()
            .users()
            .create("schema-member", "Member", None, "member")
            .unwrap();
        let member_cx = Ctx {
            user: serde_json::from_value(json!({"id": member_id, "role": "member"})).unwrap(),
            me: member_id,
            ws: steve_store::WS.into(),
            client: None,
        };

        let mut schema = steve_types::settings::schema().clone();
        schema.items.push(steve_types::settings::SettingSpec {
            key: "customGuard".into(),
            label: "Custom guard".into(),
            values: vec!["off".into(), "on".into()],
            def: "off".into(),
            live: true,
            scope: steve_types::settings::SettingScope::Workspace,
            editor: steve_types::settings::SettingEditor::WorkspaceOwner,
            labels: None,
        });

        let denied = settings_patch_with_schema(
            st.clone(),
            member_cx,
            Bytes::from_static(br#"{"customGuard":"on"}"#),
            &schema,
        )
        .await
        .unwrap_err()
        .into_response();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        assert!(
            !st.backend
                .settings_all(steve_store::WS)
                .unwrap()
                .contains_key("customGuard"),
            "rejected customGuard must not persist"
        );

        let allowed = settings_patch_with_schema(
            st.clone(),
            owner_cx,
            Bytes::from_static(br#"{"customGuard":"on"}"#),
            &schema,
        )
        .await
        .unwrap();
        assert_eq!(allowed.status(), StatusCode::OK);
        assert_eq!(
            st.backend
                .settings_all(steve_store::WS)
                .unwrap()
                .get("customGuard"),
            Some(&json!("on"))
        );
    }
}
