//! HTTP endpoints for the Proposal Pool (`/api/proposals*`, `/api/items/{id}/proposals`,
//! `/api/items/{id}/annotations/park`, `/api/parties/{id}/proposals`).

use std::collections::{BTreeSet, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use axum::extract::{Path, Query, State};
use axum::routing::{delete, get, post};
use axum::{Extension, Router};
use serde::Deserialize;
use serde_json::json;
use steve_digest::todo::{NewTodo, create as create_todo};
use steve_store::proposals as proposal_repo;
use steve_types::{
    BatchAssignProjectRequest, BatchCleanupAction, BatchCleanupProposalsRequest,
    ChooseProposalOptionRequest, CreateProposalFilterRuleRequest, CreateProposalRequest,
    DismissProposalRequest, ItemId, MAX_PROPOSAL_BATCH_SIZE, MAX_PROPOSAL_LINK_CHARS,
    MAX_PROPOSAL_LONG_TEXT_CHARS, MAX_PROPOSAL_OPTION_NOTES, MAX_PROPOSAL_OPTIONS,
    MAX_PROPOSAL_REASON_CHARS, MAX_PROPOSAL_SHORT_TEXT_CHARS, MAX_PROPOSAL_TAG_CHARS,
    MAX_PROPOSAL_TAGS, MAX_PROPOSAL_TITLE_CHARS, MergeProposalRequest, ProjectId,
    ProposalCleanupActionKind, ProposalProjectAssignMode, ProposalSourceKind, ProposalStartedMode,
    ProposalStatus, ProposalView, ReturnProposalRequest, SnoozeProposalRequest,
    StartProposalRequest, StartProposalsResponse, SynthesizeProposalsRequest,
    UpdateProposalRequest, UpdateProposalSettingsRequest,
};

use super::misc::now_ms;
use super::{ApiResult, AppState, Ctx, Noun, json_body, ok, ok_true, own, str_of};
use crate::error::ApiError;
use crate::wire::core::CreateItem;

const SEARCH_DEFAULT_LIMIT: usize = 20;
const SEARCH_MAX_LIMIT: usize = 50;
const AUDIT_DEFAULT_LIMIT: usize = 60;
const AUDIT_MAX_LIMIT: usize = 200;
const TAG_NAME_MAX_CHARS: usize = 20;

#[derive(Deserialize, Default)]
struct ListParams {
    #[serde(default)]
    q: Option<String>,
}

#[derive(Deserialize, Default)]
struct SearchParams {
    #[serde(default)]
    q: String,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize, Default)]
struct AuditParams {
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct ParkAnnotationsBody {
    #[serde(default)]
    ids: Vec<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    why_parked: Option<String>,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/proposals", get(list).post(ingest))
        .route("/proposals/search", get(search))
        .route(
            "/proposals/settings",
            get(settings_get).put(settings_update),
        )
        .route("/proposals/audit", get(audit_list))
        .route("/proposals/audit/{id}/undo", post(audit_undo))
        .route(
            "/proposals/filter-rules",
            get(filter_rules_list).post(filter_rule_create),
        )
        .route("/proposals/filter-rules/{id}", delete(filter_rule_delete))
        .route("/proposals/digest", get(digest_get))
        .route("/proposals/synthesize", post(synthesize))
        .route(
            "/proposals/batch-assign-project",
            post(batch_assign_project),
        )
        .route("/proposals/batch-cleanup", post(batch_cleanup))
        .route("/proposals/{id}", get(detail).patch(patch_one))
        .route("/proposals/{id}/option", post(choose_option))
        .route("/proposals/{id}/start", post(start_one))
        .route("/proposals/{id}/return", post(return_one))
        .route("/proposals/{id}/dismiss", post(dismiss_one))
        .route("/proposals/{id}/restore", post(restore_one))
        .route("/proposals/{id}/pull", post(pull_observing))
        .route("/proposals/{id}/snooze", post(snooze_one))
        .route("/proposals/{id}/merge", post(merge_one))
        .route("/items/{id}/proposals", get(for_item))
        .route("/items/{id}/annotations/park", post(park_annotations))
        .route("/parties/{id}/proposals", get(for_party))
}

fn store(st: &AppState) -> &steve_store::Store {
    st.domain.core.store().store()
}

fn map_store_err(err: steve_store::StoreError) -> ApiError {
    match err {
        steve_store::StoreError::NotFound(msg) => ApiError::not_found(msg.to_owned()),
        steve_store::StoreError::Rejected(msg) => ApiError::bad_request(msg),
        steve_store::StoreError::Conflict(msg) => ApiError::Json(409, msg),
        other => ApiError::internal(other.to_string()),
    }
}

fn record_api(endpoint: &'static str, ok_flag: bool, started: Instant) {
    let outcome = if ok_flag { "ok" } else { "error" };
    metrics::histogram!(
        "steve_proposals_api_seconds",
        "endpoint" => endpoint,
        "outcome" => outcome
    )
    .record(started.elapsed().as_secs_f64());
}

struct ApiTimer {
    endpoint: &'static str,
    started: Instant,
    ok: bool,
}

impl ApiTimer {
    fn new(endpoint: &'static str) -> Self {
        Self {
            endpoint,
            started: Instant::now(),
            ok: false,
        }
    }

    fn succeed(&mut self) {
        self.ok = true;
    }
}

impl Drop for ApiTimer {
    fn drop(&mut self) {
        record_api(self.endpoint, self.ok, self.started);
    }
}

static IN_FLIGHT_STARTS: OnceLock<Mutex<HashSet<(String, String)>>> = OnceLock::new();

struct ProposalStartGuard {
    keys: Vec<(String, String)>,
}

impl ProposalStartGuard {
    fn acquire(ws: &str, ids: &[&str]) -> Result<Self, ApiError> {
        let mut sorted: Vec<String> = ids.iter().map(|s| (*s).to_owned()).collect();
        sorted.sort();
        sorted.dedup();
        let set = IN_FLIGHT_STARTS.get_or_init(|| Mutex::new(HashSet::new()));
        let mut guard = set.lock().unwrap_or_else(|e| e.into_inner());
        for id in &sorted {
            let key = (ws.to_owned(), id.clone());
            if guard.contains(&key) {
                return Err(ApiError::Json(409, "proposal_start_in_progress".to_owned()));
            }
        }
        let mut acquired = Vec::with_capacity(sorted.len());
        for id in sorted {
            let key = (ws.to_owned(), id);
            guard.insert(key.clone());
            acquired.push(key);
        }
        Ok(Self { keys: acquired })
    }
}

impl Drop for ProposalStartGuard {
    fn drop(&mut self) {
        if let Some(set) = IN_FLIGHT_STARTS.get() {
            let mut guard = set.lock().unwrap_or_else(|e| e.into_inner());
            for key in &self.keys {
                guard.remove(key);
            }
        }
    }
}

fn within_chars(s: &str, max_chars: usize) -> bool {
    s.chars().count() <= max_chars
}

pub(crate) fn validate_reason_bound(reason: &str) -> Result<(), &'static str> {
    if !within_chars(reason.trim(), MAX_PROPOSAL_REASON_CHARS) {
        return Err("reason exceeds maximum length");
    }
    Ok(())
}

pub(crate) fn validate_create_proposal(req: &CreateProposalRequest) -> Result<(), Vec<String>> {
    let mut bad = Vec::new();
    let title = req.title.trim();
    if title.is_empty() || !within_chars(title, MAX_PROPOSAL_TITLE_CHARS) {
        bad.push("title".into());
    }
    if !is_safe_proposal_link(&req.source_link) {
        bad.push("source_link".into());
    }
    if !within_chars(&req.source_quote, MAX_PROPOSAL_LONG_TEXT_CHARS) {
        bad.push("source_quote".into());
    }
    if req
        .source_thread_key
        .as_deref()
        .is_some_and(|s| !within_chars(s, MAX_PROPOSAL_SHORT_TEXT_CHARS))
    {
        bad.push("source_thread_key".into());
    }
    if req
        .source_external_ref
        .as_deref()
        .is_some_and(|s| !within_chars(s, MAX_PROPOSAL_SHORT_TEXT_CHARS))
    {
        bad.push("source_external_ref".into());
    }
    if req.tags.len() > MAX_PROPOSAL_TAGS
        || req
            .tags
            .iter()
            .any(|t| !within_chars(t.trim(), MAX_PROPOSAL_TAG_CHARS))
    {
        bad.push("tags".into());
    }
    if req
        .suggested_tag
        .as_deref()
        .is_some_and(|s| !within_chars(s.trim(), MAX_PROPOSAL_TAG_CHARS))
    {
        bad.push("suggested_tag".into());
    }
    if !within_chars(&req.proposer_name, MAX_PROPOSAL_SHORT_TEXT_CHARS) {
        bad.push("proposer_name".into());
    }
    if !within_chars(&req.beneficiary_name, MAX_PROPOSAL_SHORT_TEXT_CHARS) {
        bad.push("beneficiary_name".into());
    }
    if !within_chars(&req.owner_name, MAX_PROPOSAL_SHORT_TEXT_CHARS) {
        bad.push("owner_name".into());
    }
    if !within_chars(&req.conclusion, MAX_PROPOSAL_LONG_TEXT_CHARS) {
        bad.push("conclusion".into());
    }
    if !within_chars(&req.known_context, MAX_PROPOSAL_LONG_TEXT_CHARS) {
        bad.push("known_context".into());
    }
    if !within_chars(&req.recommendation, MAX_PROPOSAL_LONG_TEXT_CHARS) {
        bad.push("recommendation".into());
    }
    if !within_chars(&req.why_parked, MAX_PROPOSAL_REASON_CHARS) {
        bad.push("why_parked".into());
    }
    if !within_chars(&req.capability_hint, MAX_PROPOSAL_SHORT_TEXT_CHARS) {
        bad.push("capability_hint".into());
    }
    if req
        .capability_connect_target
        .as_deref()
        .is_some_and(|s| !within_chars(s, MAX_PROPOSAL_SHORT_TEXT_CHARS))
    {
        bad.push("capability_connect_target".into());
    }
    if !within_chars(&req.wake_condition_label, MAX_PROPOSAL_SHORT_TEXT_CHARS) {
        bad.push("wake_condition_label".into());
    }
    if req
        .wake_target_ref
        .as_deref()
        .is_some_and(|s| !within_chars(s, MAX_PROPOSAL_SHORT_TEXT_CHARS))
    {
        bad.push("wake_target_ref".into());
    }
    if !within_chars(&req.link_reason, MAX_PROPOSAL_REASON_CHARS) {
        bad.push("link_reason".into());
    }
    if !within_chars(&req.maintenance_reason, MAX_PROPOSAL_REASON_CHARS) {
        bad.push("maintenance_reason".into());
    }
    if req.options.len() > MAX_PROPOSAL_OPTIONS
        || req.options.iter().any(|o| {
            !within_chars(&o.id, MAX_PROPOSAL_SHORT_TEXT_CHARS)
                || !within_chars(&o.title, MAX_PROPOSAL_TITLE_CHARS)
                || !within_chars(&o.summary, MAX_PROPOSAL_LONG_TEXT_CHARS)
                || o.pros.len() > MAX_PROPOSAL_OPTION_NOTES
                || o.cons.len() > MAX_PROPOSAL_OPTION_NOTES
                || o.pros
                    .iter()
                    .any(|p| !within_chars(p, MAX_PROPOSAL_SHORT_TEXT_CHARS))
                || o.cons
                    .iter()
                    .any(|c| !within_chars(c, MAX_PROPOSAL_SHORT_TEXT_CHARS))
        })
    {
        bad.push("options".into());
    }
    if bad.is_empty() { Ok(()) } else { Err(bad) }
}

fn validate_update_proposal(req: &UpdateProposalRequest) -> Result<(), Vec<String>> {
    let mut bad = Vec::new();
    if let Some(ref title) = req.title {
        let t = title.trim();
        if t.is_empty() || !within_chars(t, MAX_PROPOSAL_TITLE_CHARS) {
            bad.push("title".into());
        }
    }
    if let Some(ref tags) = req.tags
        && (tags.len() > MAX_PROPOSAL_TAGS
            || tags
                .iter()
                .any(|t| !within_chars(t.trim(), MAX_PROPOSAL_TAG_CHARS)))
    {
        bad.push("tags".into());
    }
    if let Some(Some(ref label)) = req.wake_condition_label
        && !within_chars(label, MAX_PROPOSAL_SHORT_TEXT_CHARS)
    {
        bad.push("wake_condition_label".into());
    }
    if let Some(Some(ref target)) = req.wake_target_ref
        && !within_chars(target, MAX_PROPOSAL_SHORT_TEXT_CHARS)
    {
        bad.push("wake_target_ref".into());
    }
    if let Some(ref owner) = req.owner_name
        && !within_chars(owner, MAX_PROPOSAL_SHORT_TEXT_CHARS)
    {
        bad.push("owner_name".into());
    }
    if let Some(ref why) = req.why_parked
        && !within_chars(why, MAX_PROPOSAL_REASON_CHARS)
    {
        bad.push("why_parked".into());
    }
    if bad.is_empty() { Ok(()) } else { Err(bad) }
}

fn ensure_owner_in_tx(
    w: &mut steve_store::W<'_>,
    ws: &str,
    actor: &str,
    owner_only_msg: &str,
) -> steve_store::Result<Result<(), ApiError>> {
    if !steve_core::models::is_workspace_owner(w, ws, actor)? {
        metrics::counter!(
            "steve_security_refusals_total",
            "boundary" => "workspace_settings",
            "reason" => "workspace_owner_required"
        )
        .increment(1);
        return Ok(Err(ApiError::Json(403, owner_only_msg.to_owned())));
    }
    Ok(Ok(()))
}

fn caller_display_name(c: &Ctx) -> String {
    [str_of(&c.user, "name"), str_of(&c.user, "login")]
        .into_iter()
        .map(|s| s.trim().to_owned())
        .find(|s| !s.is_empty() && !s.starts_with("usr_"))
        .unwrap_or_default()
}

fn serialize_ok<T: serde::Serialize>(val: &T) -> ApiResult {
    ok(serde_json::to_value(val).map_err(|e| ApiError::internal(e.to_string()))?)
}

fn matches_query(p: &ProposalView, q_lower: &str) -> bool {
    p.title.to_lowercase().contains(q_lower)
        || p.code.to_lowercase().contains(q_lower)
        || p.proposer_name.to_lowercase().contains(q_lower)
        || p.owner_name.to_lowercase().contains(q_lower)
        || p.source_quote.to_lowercase().contains(q_lower)
        || p.conclusion.to_lowercase().contains(q_lower)
        || p.project_name
            .as_deref()
            .is_some_and(|n| n.to_lowercase().contains(q_lower))
        || p.tags
            .iter()
            .any(|tag| tag.to_lowercase().contains(q_lower))
}

async fn resolve_tag_ids(
    st: &AppState,
    ws: &str,
    names: &[String],
) -> Result<Vec<String>, ApiError> {
    let mut clean_names = Vec::new();
    for raw in names {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !clean_names.iter().any(|x| x == trimmed) {
            clean_names.push(trimmed.to_owned());
        }
    }
    if clean_names.is_empty() {
        return Ok(Vec::new());
    }
    let ws_r = ws.to_owned();
    let existing = st.read(move |r| Ok(r.tags_list(&ws_r)?)).await?;
    let mut out = BTreeSet::new();
    let mut missing = Vec::new();
    for name in clean_names {
        let found = existing.iter().find(|tag| {
            str_of(tag, "id") == name
                || str_of(tag, "name").eq_ignore_ascii_case(&name)
                || str_of(tag, "name") == name
        });
        if let Some(tag) = found {
            out.insert(str_of(tag, "id"));
        } else {
            missing.push(name);
        }
    }
    if !missing.is_empty() {
        let ws_w = ws.to_owned();
        let created = st
            .write(move |w| {
                let mut ids = Vec::with_capacity(missing.len());
                for name in missing {
                    let short: String = name.chars().take(TAG_NAME_MAX_CHARS).collect();
                    if let Some(dup) = w.tag_by_name(&ws_w, &short)? {
                        ids.push(str_of(&dup, "id"));
                    } else {
                        let tag = w.tag_create(&ws_w, &short, "topic", &short, "Steve")?;
                        ids.push(str_of(&tag, "id"));
                    }
                }
                Ok(ids)
            })
            .await?;
        for id in created {
            out.insert(id);
        }
    }
    Ok(out.into_iter().collect())
}

async fn sync_started_plugins(
    st: &AppState,
    ws: &str,
    proposals: &[ProposalView],
    item_id: Option<&str>,
) {
    let Some(mods) = st.modules.as_ref() else {
        return;
    };
    let raw_store = store(st);
    for sync in mods.registry.proposal_syncs() {
        for p in proposals {
            if let Err(err) = sync.sync_started(raw_store, ws, p, item_id).await {
                tracing::warn!(
                    provider = sync.provider().as_str(),
                    proposal = %p.id,
                    "proposal external sync on start: {err}"
                );
            }
        }
    }
}

async fn sync_closed_plugins(st: &AppState, ws: &str, proposal: &ProposalView, done: bool) {
    let Some(mods) = st.modules.as_ref() else {
        return;
    };
    let raw_store = store(st);
    for sync in mods.registry.proposal_syncs() {
        if let Err(err) = sync.sync_closed(raw_store, ws, proposal, done).await {
            tracing::warn!(
                provider = sync.provider().as_str(),
                proposal = %proposal.id,
                "proposal external sync on close: {err}"
            );
        }
    }
}

async fn list(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Query(params): Query<ListParams>,
) -> ApiResult {
    let mut timer = ApiTimer::new("list");
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let mut payload = tokio::task::spawn_blocking(move || {
        raw_store.read(|r| proposal_repo::list_proposals(r, &ws, now))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;
    if let Some(q) = params.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let q_lower = q.to_lowercase();
        payload.attention.retain(|p| matches_query(p, &q_lower));
        payload.resting.retain(|p| matches_query(p, &q_lower));
        payload.observing.retain(|p| matches_query(p, &q_lower));
        payload
            .started_or_closed
            .retain(|p| matches_query(p, &q_lower));
    }
    let out = serialize_ok(&payload)?;
    timer.succeed();
    Ok(out)
}

/// Allows empty strings, in-app hash/root-relative paths (rejecting protocol-relative `//`),
/// and `http:` / `https:` URLs with a non-empty host, capped at `MAX_PROPOSAL_LINK_CHARS`,
/// rejecting whitespace, Unicode/ASCII control characters, and backslashes.
pub(crate) fn is_safe_proposal_link(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() {
        return true;
    }
    if s.chars().count() > MAX_PROPOSAL_LINK_CHARS {
        return false;
    }
    if s.chars()
        .any(|ch| ch.is_whitespace() || ch.is_control() || ch == '\\')
    {
        return false;
    }
    if s.starts_with("#/") || (s.starts_with('/') && !s.starts_with("//")) {
        return true;
    }
    let rest = if s
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
    {
        &s[7..]
    } else if s
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        &s[8..]
    } else {
        return false;
    };
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..host_end];
    !authority.is_empty() && !authority.starts_with(':')
}

async fn ingest(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: axum::body::Bytes,
) -> ApiResult {
    let mut timer = ApiTimer::new("ingest");
    let req: CreateProposalRequest = json_body(&b)?;
    if let Err(fields) = validate_create_proposal(&req) {
        return Err(ApiError::Invalid(fields));
    }
    let source_label = req.source_kind.as_str();
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let actor = c.me.clone();
    let req_clone = req.clone();
    let out = tokio::task::spawn_blocking(move || {
        raw_store.write(|w| proposal_repo::ingest_proposal(w, &ws, &actor, &req_clone, now))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;
    let outcome_label = serde_json::to_value(out.outcome)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned());
    let resp = serialize_ok(&out)?;
    timer.succeed();
    metrics::counter!(
        "steve_proposals_ingest_total",
        "source_kind" => source_label,
        "outcome" => outcome_label
    )
    .increment(1);
    Ok(resp)
}

async fn search(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Query(params): Query<SearchParams>,
) -> ApiResult {
    let mut timer = ApiTimer::new("search");
    let limit = params
        .limit
        .unwrap_or(SEARCH_DEFAULT_LIMIT)
        .clamp(1, SEARCH_MAX_LIMIT);
    let q: String = params
        .q
        .chars()
        .take(MAX_PROPOSAL_SHORT_TEXT_CHARS)
        .collect();
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let proposals = tokio::task::spawn_blocking(move || {
        raw_store.read(|r| proposal_repo::search_records(r, &ws, &q, limit, now))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;
    let resp = ok(json!({
        "kind": "records",
        "proposals": proposals,
    }))?;
    timer.succeed();
    Ok(resp)
}

async fn detail(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    let mut timer = ApiTimer::new("detail");
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let res = tokio::task::spawn_blocking(move || {
        raw_store.read(|r| proposal_repo::get_detail(r, &ws, &id, now))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;
    let resp = serialize_ok(&res)?;
    timer.succeed();
    Ok(resp)
}

async fn patch_one(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: axum::body::Bytes,
) -> ApiResult {
    let mut timer = ApiTimer::new("patch");
    let req: UpdateProposalRequest = json_body(&b)?;
    if let Err(fields) = validate_update_proposal(&req) {
        return Err(ApiError::Invalid(fields));
    }
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let updated = tokio::task::spawn_blocking(move || {
        raw_store.write(|w| proposal_repo::update_proposal(w, &ws, &id, &req, now))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;
    let resp = serialize_ok(&updated)?;
    timer.succeed();
    metrics::counter!("steve_proposals_action_total", "action" => "update").increment(1);
    Ok(resp)
}

async fn choose_option(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: axum::body::Bytes,
) -> ApiResult {
    let mut timer = ApiTimer::new("choose_option");
    let req: ChooseProposalOptionRequest = json_body(&b)?;
    if !within_chars(&req.option_id, MAX_PROPOSAL_SHORT_TEXT_CHARS) {
        return Err(ApiError::Invalid(vec!["option_id".into()]));
    }
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let updated = tokio::task::spawn_blocking(move || {
        raw_store.write(|w| proposal_repo::choose_option(w, &ws, &id, &req.option_id, now))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;
    let resp = serialize_ok(&updated)?;
    timer.succeed();
    metrics::counter!("steve_proposals_action_total", "action" => "choose_option").increment(1);
    Ok(resp)
}

async fn start_one(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: axum::body::Bytes,
) -> ApiResult {
    let mut timer = ApiTimer::new("start");
    let req: StartProposalRequest = if b.is_empty() {
        StartProposalRequest::default()
    } else {
        json_body(&b)?
    };
    if req
        .title_override
        .as_deref()
        .is_some_and(|t| !within_chars(t.trim(), MAX_PROPOSAL_TITLE_CHARS))
    {
        return Err(ApiError::Invalid(vec!["title_override".into()]));
    }
    let _claim = ProposalStartGuard::acquire(&c.ws, &[id.as_str()])?;
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws_r = c.ws.clone();
    let id_r = id.clone();
    let proj_check = req.project_id.clone();
    let detail = tokio::task::spawn_blocking(move || {
        raw_store.read(|r| {
            if let Some(ref pid) = proj_check {
                proposal_repo::verify_project_in_workspace(r, &ws_r, pid.as_str())?;
            }
            proposal_repo::get_detail(r, &ws_r, &id_r, now)
        })
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;

    if !matches!(
        detail.proposal.status,
        ProposalStatus::Resting | ProposalStatus::Observing
    ) {
        return Err(ApiError::Json(
            409,
            format!(
                "proposal {} is not startable from status {}",
                id,
                detail.proposal.status.as_str()
            ),
        ));
    }

    let title = req
        .title_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| detail.proposal.title.clone());

    if req.owner_todo {
        let raw_store_w = store(&st).clone();
        let ws_w = c.ws.clone();
        let me_w = c.me.clone();
        let wake_at = detail.proposal.wake_at;
        let parties: Vec<String> = detail
            .proposal
            .proposer_party_id
            .iter()
            .map(|p| p.as_str().to_owned())
            .collect();
        let started_res = tokio::task::spawn_blocking(move || {
            raw_store_w.write(|w| {
                let todo_id = create_todo(
                    w,
                    &NewTodo {
                        ws: &ws_w,
                        owner: &me_w,
                        text: &title,
                        due: wake_at,
                        writer: "Steve",
                        parties,
                        kind: "todo",
                        ..NewTodo::with_origin(steve_types::TodoOrigin::requested_owner())
                    },
                    now,
                )?;
                let updated = proposal_repo::mark_started_single(
                    w,
                    &ws_w,
                    &me_w,
                    &id,
                    &todo_id,
                    ProposalStartedMode::OwnerTodo,
                    now,
                )?;
                Ok(StartProposalsResponse {
                    item_id: ItemId::from(todo_id),
                    proposals: vec![updated],
                })
            })
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .map_err(map_store_err)?;
        let resp = serialize_ok(&started_res)?;
        timer.succeed();
        metrics::counter!("steve_proposals_action_total", "action" => "start_owner_todo")
            .increment(1);
        return Ok(resp);
    }

    let goal = proposal_repo::compose_single_item_goal(&detail.proposal);
    let project = req
        .project_id
        .or_else(|| detail.proposal.project_id.clone());
    let tag_ids = resolve_tag_ids(&st, &c.ws, &detail.proposal.tags).await?;
    let item = st
        .domain
        .create_item(CreateItem {
            ws: c.ws.clone(),
            goal,
            title,
            bot: req.bot_id,
            team: None,
            node: None,
            node_tags: Vec::new(),
            required_specialties: Vec::new(),
            deps: Vec::new(),
            project: project.map(|p| Some(p.as_str().to_owned())),
            tag_ids,
            source: (
                format!("proposal:{}", detail.proposal.code),
                steve_types::ItemSourceKind::Manual,
            ),
            mode: "start".to_owned(),
            actor: c.me.clone(),
            opening: None,
            title_fallback: false,
        })
        .await?;
    let created_item_id = str_of(&item, "id");
    let raw_store_w = store(&st).clone();
    let ws_w = c.ws.clone();
    let me_w = c.me.clone();
    let item_id_w = created_item_id.clone();
    let mark_res = tokio::task::spawn_blocking(move || {
        raw_store_w.write(|w| {
            proposal_repo::mark_started_single(
                w,
                &ws_w,
                &me_w,
                &id,
                &item_id_w,
                ProposalStartedMode::Single,
                now,
            )
        })
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err);
    let updated = match mark_res {
        Ok(v) => v,
        Err(err) => {
            if let Err(drop_err) = st.domain.item_action(&created_item_id, "drop", &c.me).await {
                tracing::warn!(
                    item = %created_item_id,
                    "failed to roll back orphan item after start conflict: {drop_err}"
                );
            }
            return Err(err);
        }
    };

    sync_started_plugins(
        &st,
        &c.ws,
        std::slice::from_ref(&updated),
        Some(&created_item_id),
    )
    .await;
    let resp = serialize_ok(&StartProposalsResponse {
        item_id: ItemId::from(created_item_id),
        proposals: vec![updated],
    })?;
    timer.succeed();
    metrics::counter!("steve_proposals_action_total", "action" => "start").increment(1);
    Ok(resp)
}

async fn synthesize(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: axum::body::Bytes,
) -> ApiResult {
    let mut timer = ApiTimer::new("synthesize");
    let req: SynthesizeProposalsRequest = json_body(&b)?;
    let title = req.title.trim().to_owned();
    if title.is_empty() || !within_chars(&title, MAX_PROPOSAL_TITLE_CHARS) {
        return Err(ApiError::Invalid(vec!["title".to_owned()]));
    }
    if req.proposal_ids.is_empty() || req.proposal_ids.len() > MAX_PROPOSAL_BATCH_SIZE {
        return Err(ApiError::Invalid(vec!["proposal_ids".to_owned()]));
    }
    let claim_refs: Vec<&str> = req.proposal_ids.iter().map(|id| id.as_str()).collect();
    let _claim = ProposalStartGuard::acquire(&c.ws, &claim_refs)?;
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws_r = c.ws.clone();
    let ids_r = req.proposal_ids.clone();
    let proj_check = req.project_id.clone();
    let views = tokio::task::spawn_blocking(move || {
        raw_store.read(|r| {
            if let Some(ref pid) = proj_check {
                proposal_repo::verify_project_in_workspace(r, &ws_r, pid.as_str())?;
            }
            proposal_repo::validate_same_project_proposals(r, &ws_r, &ids_r, now)
        })
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;

    let (goal, inferred_project, union_tags) = proposal_repo::compose_parent_item_goal(&views);
    let project = req.project_id.or(inferred_project);
    let tag_ids = resolve_tag_ids(&st, &c.ws, &union_tags).await?;

    let item = st
        .domain
        .create_item(CreateItem {
            ws: c.ws.clone(),
            goal,
            title,
            bot: req.bot_id,
            team: None,
            node: None,
            node_tags: Vec::new(),
            required_specialties: Vec::new(),
            deps: Vec::new(),
            project: project.map(|p| Some(p.as_str().to_owned())),
            tag_ids,
            source: (
                "proposal:synthesize".to_owned(),
                steve_types::ItemSourceKind::Manual,
            ),
            mode: "start".to_owned(),
            actor: c.me.clone(),
            opening: None,
            title_fallback: false,
        })
        .await?;
    let parent_item_id = str_of(&item, "id");
    let raw_store_w = store(&st).clone();
    let ws_w = c.ws.clone();
    let me_w = c.me.clone();
    let ids_w = req.proposal_ids;
    let item_id_w = parent_item_id.clone();
    let mark_res = tokio::task::spawn_blocking(move || {
        raw_store_w.write(|w| {
            proposal_repo::mark_started_parent_synthesis(w, &ws_w, &me_w, &ids_w, &item_id_w, now)
        })
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err);
    let updated = match mark_res {
        Ok(v) => v,
        Err(err) => {
            if let Err(drop_err) = st.domain.item_action(&parent_item_id, "drop", &c.me).await {
                tracing::warn!(
                    item = %parent_item_id,
                    "failed to roll back orphan synthesized item after conflict: {drop_err}"
                );
            }
            return Err(err);
        }
    };

    sync_started_plugins(&st, &c.ws, &updated, Some(&parent_item_id)).await;
    let resp = serialize_ok(&StartProposalsResponse {
        item_id: ItemId::from(parent_item_id),
        proposals: updated,
    })?;
    timer.succeed();
    metrics::counter!("steve_proposals_action_total", "action" => "synthesize").increment(1);
    Ok(resp)
}

async fn return_one(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: axum::body::Bytes,
) -> ApiResult {
    let mut timer = ApiTimer::new("return");
    let req: ReturnProposalRequest = json_body(&b)?;
    if validate_reason_bound(&req.reason).is_err() {
        return Err(ApiError::Invalid(vec!["reason".into()]));
    }
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let actor = c.me.clone();
    let parent_id = req.parent_item_id.map(|p| p.as_str().to_owned());
    let updated = tokio::task::spawn_blocking(move || {
        raw_store.write(|w| {
            proposal_repo::return_from_parent(
                w,
                &ws,
                &actor,
                &id,
                parent_id.as_deref(),
                &req.reason,
                now,
            )
        })
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;
    let resp = serialize_ok(&updated)?;
    timer.succeed();
    metrics::counter!("steve_proposals_action_total", "action" => "return").increment(1);
    Ok(resp)
}

async fn dismiss_one(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: axum::body::Bytes,
) -> ApiResult {
    let mut timer = ApiTimer::new("dismiss");
    let req: DismissProposalRequest = json_body(&b)?;
    if validate_reason_bound(&req.reason).is_err() {
        return Err(ApiError::Invalid(vec!["reason".into()]));
    }
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let actor = c.me.clone();
    let updated = tokio::task::spawn_blocking(move || {
        raw_store.write(|w| proposal_repo::dismiss_proposal(w, &ws, &actor, &id, &req.reason, now))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;
    sync_closed_plugins(&st, &c.ws, &updated, false).await;
    let resp = serialize_ok(&updated)?;
    timer.succeed();
    metrics::counter!("steve_proposals_action_total", "action" => "dismiss").increment(1);
    Ok(resp)
}

async fn restore_one(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    let mut timer = ApiTimer::new("restore");
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let actor = c.me.clone();
    let updated = tokio::task::spawn_blocking(move || {
        raw_store.write(|w| proposal_repo::restore_proposal(w, &ws, &actor, &id, now))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;
    let resp = serialize_ok(&updated)?;
    timer.succeed();
    metrics::counter!("steve_proposals_action_total", "action" => "restore").increment(1);
    Ok(resp)
}

async fn pull_observing(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    let mut timer = ApiTimer::new("pull");
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let actor = c.me.clone();
    let updated = tokio::task::spawn_blocking(move || {
        raw_store.write(|w| proposal_repo::pull_from_observing(w, &ws, &actor, &id, now))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;
    let resp = serialize_ok(&updated)?;
    timer.succeed();
    metrics::counter!("steve_proposals_action_total", "action" => "pull_observing").increment(1);
    Ok(resp)
}

async fn snooze_one(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: axum::body::Bytes,
) -> ApiResult {
    let mut timer = ApiTimer::new("snooze");
    let req: SnoozeProposalRequest = if b.is_empty() {
        SnoozeProposalRequest { until_ms: None }
    } else {
        json_body(&b)?
    };
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let updated = tokio::task::spawn_blocking(move || {
        raw_store.write(|w| proposal_repo::snooze_proposal(w, &ws, &id, req.until_ms, now))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;
    let resp = serialize_ok(&updated)?;
    timer.succeed();
    metrics::counter!("steve_proposals_action_total", "action" => "snooze").increment(1);
    Ok(resp)
}

async fn merge_one(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: axum::body::Bytes,
) -> ApiResult {
    let mut timer = ApiTimer::new("merge");
    let req: MergeProposalRequest = json_body(&b)?;
    if validate_reason_bound(&req.reason).is_err() {
        return Err(ApiError::Invalid(vec!["reason".into()]));
    }
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let actor = c.me.clone();
    let updated = tokio::task::spawn_blocking(move || {
        raw_store.write(|w| {
            proposal_repo::merge_into(
                w,
                &ws,
                &actor,
                &id,
                req.target_proposal_id.as_str(),
                &req.reason,
                now,
            )
        })
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;
    let resp = serialize_ok(&updated)?;
    timer.succeed();
    metrics::counter!("steve_proposals_action_total", "action" => "merge").increment(1);
    Ok(resp)
}

async fn batch_assign_project(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: axum::body::Bytes,
) -> ApiResult {
    let mut timer = ApiTimer::new("batch_assign_project");
    let req: BatchAssignProjectRequest = json_body(&b)?;
    if req.proposal_ids.is_empty() || req.proposal_ids.len() > MAX_PROPOSAL_BATCH_SIZE {
        return Err(ApiError::Invalid(vec!["proposal_ids".to_owned()]));
    }
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let updated = tokio::task::spawn_blocking(move || {
        raw_store.write(|w| {
            proposal_repo::batch_assign_project(
                w,
                &ws,
                &req.proposal_ids,
                req.project_id.as_str(),
                now,
            )
        })
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;
    let resp = ok(json!({ "updated": updated }))?;
    timer.succeed();
    metrics::counter!("steve_proposals_action_total", "action" => "batch_assign_project")
        .increment(1);
    Ok(resp)
}

async fn batch_cleanup(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: axum::body::Bytes,
) -> ApiResult {
    let mut timer = ApiTimer::new("batch_cleanup");
    let req: BatchCleanupProposalsRequest = json_body(&b)?;
    if req.actions.is_empty() || req.actions.len() > MAX_PROPOSAL_BATCH_SIZE {
        return Err(ApiError::Invalid(vec!["actions".to_owned()]));
    }
    let mut seen_ids = HashSet::with_capacity(req.actions.len());
    for entry in &req.actions {
        if !seen_ids.insert(entry.proposal_id.as_str()) {
            return Err(ApiError::Invalid(vec!["actions".to_owned()]));
        }
        if validate_reason_bound(&entry.reason).is_err() {
            return Err(ApiError::Invalid(vec!["reason".to_owned()]));
        }
    }
    let now = now_ms();
    let mut processed = 0usize;
    let mut started_items = Vec::new();
    for BatchCleanupAction {
        proposal_id,
        action,
        reason,
        snooze_until,
    } in req.actions
    {
        let raw_store = store(&st).clone();
        let ws = c.ws.clone();
        let me = c.me.clone();
        match action {
            ProposalCleanupActionKind::KeepResting => {
                tokio::task::spawn_blocking(move || {
                    raw_store.write(|w| {
                        proposal_repo::snooze_proposal(
                            w,
                            &ws,
                            proposal_id.as_str(),
                            snooze_until,
                            now,
                        )
                    })
                })
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?
                .map_err(map_store_err)?;
                processed += 1;
            }
            ProposalCleanupActionKind::Dismiss => {
                let final_reason = if reason.trim().is_empty() {
                    "batch_cleanup".to_owned()
                } else {
                    reason
                };
                let updated = tokio::task::spawn_blocking(move || {
                    raw_store.write(|w| {
                        proposal_repo::dismiss_proposal(
                            w,
                            &ws,
                            &me,
                            proposal_id.as_str(),
                            &final_reason,
                            now,
                        )
                    })
                })
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?
                .map_err(map_store_err)?;
                sync_closed_plugins(&st, &c.ws, &updated, false).await;
                processed += 1;
            }
            ProposalCleanupActionKind::Start => {
                let _claim = ProposalStartGuard::acquire(&c.ws, &[proposal_id.as_str()])?;
                let raw_store_r = store(&st).clone();
                let ws_r = c.ws.clone();
                let pid_r = proposal_id.as_str().to_owned();
                let detail = tokio::task::spawn_blocking(move || {
                    raw_store_r.read(|r| proposal_repo::get_detail(r, &ws_r, &pid_r, now))
                })
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?
                .map_err(map_store_err)?;
                if !matches!(
                    detail.proposal.status,
                    ProposalStatus::Resting | ProposalStatus::Observing
                ) {
                    return Err(ApiError::Json(
                        409,
                        format!(
                            "proposal {} is not startable from status {}",
                            proposal_id.as_str(),
                            detail.proposal.status.as_str()
                        ),
                    ));
                }
                let goal = proposal_repo::compose_single_item_goal(&detail.proposal);
                let tag_ids = resolve_tag_ids(&st, &c.ws, &detail.proposal.tags).await?;
                let item = st
                    .domain
                    .create_item(CreateItem {
                        ws: c.ws.clone(),
                        goal,
                        title: detail.proposal.title.clone(),
                        bot: None,
                        team: None,
                        node: None,
                        node_tags: Vec::new(),
                        required_specialties: Vec::new(),
                        deps: Vec::new(),
                        project: detail
                            .proposal
                            .project_id
                            .clone()
                            .map(|p| Some(p.as_str().to_owned())),
                        tag_ids,
                        source: (
                            format!("proposal:{}", detail.proposal.code),
                            steve_types::ItemSourceKind::Manual,
                        ),
                        mode: "start".to_owned(),
                        actor: c.me.clone(),
                        opening: None,
                        title_fallback: false,
                    })
                    .await?;
                let created_item_id = str_of(&item, "id");
                let raw_store_w = store(&st).clone();
                let ws_w = c.ws.clone();
                let me_w = c.me.clone();
                let pid_w = proposal_id.as_str().to_owned();
                let item_id_w = created_item_id.clone();
                let mark_res = tokio::task::spawn_blocking(move || {
                    raw_store_w.write(|w| {
                        proposal_repo::mark_started_single(
                            w,
                            &ws_w,
                            &me_w,
                            &pid_w,
                            &item_id_w,
                            ProposalStartedMode::Single,
                            now,
                        )
                    })
                })
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?
                .map_err(map_store_err);
                let updated = match mark_res {
                    Ok(v) => v,
                    Err(err) => {
                        if let Err(drop_err) =
                            st.domain.item_action(&created_item_id, "drop", &c.me).await
                        {
                            tracing::warn!(
                                item = %created_item_id,
                                "failed to roll back orphan cleanup item after conflict: {drop_err}"
                            );
                        }
                        return Err(err);
                    }
                };
                sync_started_plugins(
                    &st,
                    &c.ws,
                    std::slice::from_ref(&updated),
                    Some(&created_item_id),
                )
                .await;
                started_items.push(created_item_id);
                processed += 1;
            }
        }
    }
    let resp = ok(json!({ "processed": processed, "started_items": started_items }))?;
    timer.succeed();
    metrics::counter!("steve_proposals_action_total", "action" => "batch_cleanup").increment(1);
    Ok(resp)
}

async fn settings_get(State(st): State<AppState>, Extension(c): Extension<Ctx>) -> ApiResult {
    let mut timer = ApiTimer::new("settings_get");
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let settings = tokio::task::spawn_blocking(move || {
        raw_store.read(|r| proposal_repo::get_settings(r, &ws))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;
    let resp = serialize_ok(&settings)?;
    timer.succeed();
    Ok(resp)
}

async fn settings_update(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: axum::body::Bytes,
) -> ApiResult {
    let mut timer = ApiTimer::new("settings_update");
    let req: UpdateProposalSettingsRequest = json_body(&b)?;
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let actor = c.me.clone();
    let owner_only_msg = steve_i18n::t!("hub.settings.owner_only");
    let (settings, _audit) = tokio::task::spawn_blocking(move || {
        raw_store
            .write(|w| {
                if let Err(err) = ensure_owner_in_tx(w, &ws, &actor, &owner_only_msg)? {
                    return Ok(Err(err));
                }
                proposal_repo::update_settings(w, &ws, &actor, &req, now).map(Ok)
            })
            .map_err(map_store_err)?
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;
    let resp = serialize_ok(&settings)?;
    timer.succeed();
    metrics::counter!("steve_proposals_action_total", "action" => "settings_update").increment(1);
    Ok(resp)
}

async fn audit_list(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Query(params): Query<AuditParams>,
) -> ApiResult {
    let mut timer = ApiTimer::new("audit_list");
    let limit = params
        .limit
        .unwrap_or(AUDIT_DEFAULT_LIMIT)
        .clamp(1, AUDIT_MAX_LIMIT);
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let logs = tokio::task::spawn_blocking(move || {
        raw_store.read(|r| proposal_repo::list_audit_logs(r, &ws, limit as u64))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;
    let resp = ok(json!({ "logs": logs }))?;
    timer.succeed();
    Ok(resp)
}

async fn audit_undo(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    let mut timer = ApiTimer::new("audit_undo");
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let actor = c.me.clone();
    let owner_only_msg = steve_i18n::t!("hub.settings.owner_only");
    let undone = tokio::task::spawn_blocking(move || {
        raw_store
            .write(|w| {
                if proposal_repo::audit_entry_undo_kind(w, &ws, &id)?
                    == Some(steve_types::ProposalUndoKind::RestoreSettings)
                    && let Err(err) = ensure_owner_in_tx(w, &ws, &actor, &owner_only_msg)?
                {
                    return Ok(Err(err));
                }
                proposal_repo::undo_audit(w, &ws, &actor, &id, now).map(Ok)
            })
            .map_err(map_store_err)?
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;
    let resp = serialize_ok(&undone)?;
    timer.succeed();
    metrics::counter!("steve_proposals_action_total", "action" => "audit_undo").increment(1);
    Ok(resp)
}

async fn filter_rules_list(State(st): State<AppState>, Extension(c): Extension<Ctx>) -> ApiResult {
    let mut timer = ApiTimer::new("filter_rules_list");
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let rules = tokio::task::spawn_blocking(move || {
        raw_store.read(|r| proposal_repo::list_filter_rules(r, &ws))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;
    let resp = ok(json!({ "rules": rules }))?;
    timer.succeed();
    Ok(resp)
}

async fn filter_rule_create(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: axum::body::Bytes,
) -> ApiResult {
    let mut timer = ApiTimer::new("filter_rule_create");
    let req: CreateProposalFilterRuleRequest = json_body(&b)?;
    if !within_chars(req.target_value.trim(), MAX_PROPOSAL_SHORT_TEXT_CHARS) {
        return Err(ApiError::Invalid(vec!["target_value".into()]));
    }
    if validate_reason_bound(&req.reason).is_err() {
        return Err(ApiError::Invalid(vec!["reason".into()]));
    }
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let actor = c.me.clone();
    let owner_only_msg = steve_i18n::t!("hub.settings.owner_only");
    let rule = tokio::task::spawn_blocking(move || {
        raw_store
            .write(|w| {
                if let Err(err) = ensure_owner_in_tx(w, &ws, &actor, &owner_only_msg)? {
                    return Ok(Err(err));
                }
                proposal_repo::upsert_filter_rule(w, &ws, &req, now).map(Ok)
            })
            .map_err(map_store_err)?
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;
    let resp = serialize_ok(&rule)?;
    timer.succeed();
    metrics::counter!("steve_proposals_action_total", "action" => "filter_rule_create")
        .increment(1);
    Ok(resp)
}

async fn filter_rule_delete(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    let mut timer = ApiTimer::new("filter_rule_delete");
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let actor = c.me.clone();
    let owner_only_msg = steve_i18n::t!("hub.settings.owner_only");
    let deleted = tokio::task::spawn_blocking(move || {
        raw_store
            .write(|w| {
                if let Err(err) = ensure_owner_in_tx(w, &ws, &actor, &owner_only_msg)? {
                    return Ok(Err(err));
                }
                proposal_repo::delete_filter_rule(w, &ws, &id).map(Ok)
            })
            .map_err(map_store_err)?
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;
    if !deleted {
        return Err(ApiError::not_found("filter_rule_not_found".to_owned()));
    }
    let resp = ok_true()?;
    timer.succeed();
    metrics::counter!("steve_proposals_action_total", "action" => "filter_rule_delete")
        .increment(1);
    Ok(resp)
}

async fn digest_get(State(st): State<AppState>, Extension(c): Extension<Ctx>) -> ApiResult {
    let mut timer = ApiTimer::new("digest");
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let digest = tokio::task::spawn_blocking(move || {
        raw_store.read(|r| proposal_repo::weekly_digest(r, &ws, now))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;
    let resp = serialize_ok(&digest)?;
    timer.succeed();
    Ok(resp)
}

async fn for_item(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    let mut timer = ApiTimer::new("for_item");
    let (item_id, ws_check) = (id.clone(), c.ws.clone());
    st.read(move |r| Ok(own(r.item_get(&item_id)?, &ws_check, Noun::Item)?))
        .await?;
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let res = tokio::task::spawn_blocking(move || {
        raw_store.read(|r| proposal_repo::proposals_for_item(r, &ws, &id))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;
    let resp = serialize_ok(&res)?;
    timer.succeed();
    Ok(resp)
}

async fn for_party(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    let mut timer = ApiTimer::new("for_party");
    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let rows = tokio::task::spawn_blocking(move || {
        raw_store.read(|r| {
            proposal_repo::verify_party_in_workspace(r, &ws, &id)?;
            proposal_repo::proposals_for_party(r, &ws, &id, now)
        })
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;
    let resp = ok(json!({ "proposals": rows }))?;
    timer.succeed();
    Ok(resp)
}

async fn park_annotations(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: axum::body::Bytes,
) -> ApiResult {
    let mut timer = ApiTimer::new("park_annotations");
    let req: ParkAnnotationsBody = if b.is_empty() {
        ParkAnnotationsBody {
            ids: Vec::new(),
            title: None,
            why_parked: None,
        }
    } else {
        json_body(&b)?
    };
    if req.ids.len() > MAX_PROPOSAL_BATCH_SIZE {
        return Err(ApiError::Invalid(vec!["ids".into()]));
    }
    if req
        .title
        .as_deref()
        .is_some_and(|t| !within_chars(t.trim(), MAX_PROPOSAL_TITLE_CHARS))
    {
        return Err(ApiError::Invalid(vec!["title".into()]));
    }
    if req
        .why_parked
        .as_deref()
        .is_some_and(|w| validate_reason_bound(w).is_err())
    {
        return Err(ApiError::Invalid(vec!["why_parked".into()]));
    }
    let (item_id, ws_check) = (id.clone(), c.ws.clone());
    let (item_obj, notes) = st
        .read(move |r| {
            let item_obj = own(r.item_get(&item_id)?, &ws_check, Noun::Item)?;
            let notes = r.annotations_list(&item_id)?;
            Ok((item_obj, notes))
        })
        .await?;

    let selected: Vec<_> = notes
        .into_iter()
        .filter(|n| str_of(n, "status") == "draft")
        .filter(|n| req.ids.is_empty() || req.ids.iter().any(|x| x == &str_of(n, "id")))
        .collect();
    if selected.is_empty() {
        return Err(ApiError::bad_request(
            "no draft annotations selected to park".to_owned(),
        ));
    }

    let note_ids: Vec<String> = selected.iter().map(|n| str_of(n, "id")).collect();
    let mut quote_lines = Vec::with_capacity(selected.len());
    for a in &selected {
        let path = str_of(a, "path");
        let note = str_of(a, "note");
        if path.trim().is_empty() {
            quote_lines.push(note);
        } else {
            quote_lines.push(format!("[{}] {}", path.trim(), note));
        }
    }
    let first_note = str_of(&selected[0], "note");
    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let clean: String = first_note.split_whitespace().collect::<Vec<_>>().join(" ");
            let clipped: String = clean.chars().take(72).collect();
            if clipped.is_empty() {
                str_of(&item_obj, "title")
            } else {
                clipped
            }
        });
    let project_id = {
        let p = str_of(&item_obj, "project_id");
        if p.is_empty() {
            None
        } else {
            Some(ProjectId::from(p))
        }
    };
    let project_assign_mode = project_id
        .as_ref()
        .map(|_| ProposalProjectAssignMode::Deterministic);
    let display_name = caller_display_name(&c);
    let source_quote: String = quote_lines
        .join("\n")
        .chars()
        .take(MAX_PROPOSAL_LONG_TEXT_CHARS)
        .collect();
    let item_title = str_of(&item_obj, "title");
    let create_req = CreateProposalRequest {
        title,
        source_kind: ProposalSourceKind::Feedback,
        source_quote,
        source_link: format!("#/items/{id}"),
        source_thread_key: Some(format!("item-feedback:{id}")),
        source_external_ref: None,
        project_id,
        project_assign_mode,
        tags: Vec::new(),
        suggested_tag: None,
        proposer_party_id: None,
        proposer_name: display_name.clone(),
        beneficiary_party_id: None,
        beneficiary_name: String::new(),
        owner_party_id: None,
        owner_name: display_name,
        conclusion: String::new(),
        known_context: item_title,
        options: Vec::new(),
        recommendation: String::new(),
        why_parked: req.why_parked.unwrap_or_default(),
        capability_kind: None,
        capability_hint: String::new(),
        capability_connect_target: None,
        wake_kind: None,
        wake_at: None,
        wake_lead_ms: None,
        wake_condition_label: String::new(),
        wake_target_ref: None,
        link_reason: String::new(),
        related_item_id: Some(ItemId::from(id.clone())),
        related_proposal_id: None,
        origin_offer_message_id: None,
        origin_offer_id: None,
        is_auto: false,
        is_maintenance: false,
        maintenance_reason: String::new(),
    };

    let now = now_ms();
    let raw_store = store(&st).clone();
    let ws = c.ws.clone();
    let actor = c.me.clone();
    let item_id_w = id;
    let out = tokio::task::spawn_blocking(move || {
        raw_store.write(|w| {
            let removed = proposal_repo::remove_draft_annotations(w, &ws, &item_id_w, &note_ids)?;
            if removed == 0 {
                return Err(steve_store::StoreError::Conflict(
                    "draft_annotations_already_removed".into(),
                ));
            }
            proposal_repo::ingest_proposal(w, &ws, &actor, &create_req, now)
        })
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(map_store_err)?;

    let resp = serialize_ok(&out)?;
    timer.succeed();
    metrics::counter!("steve_proposals_action_total", "action" => "park_annotations").increment(1);
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::is_safe_proposal_link;
    use steve_types::MAX_PROPOSAL_LINK_CHARS;

    #[test]
    fn proposal_link_validation_allows_safe_and_rejects_unsafe_schemes() {
        for ok in [
            "",
            "#/",
            "#/items/ST-1",
            "/api/proposals",
            "http://example.com/path?a=1#b",
            "https://example.com/issue/42",
            "HTTPS://EXAMPLE.COM/issue/42",
            "http://例え.jp",
            "https://例え.jp/路径?k=1",
        ] {
            assert!(is_safe_proposal_link(ok), "expected safe link: {ok:?}");
        }
        let too_long = format!(
            "https://example.com/{}",
            "a".repeat(MAX_PROPOSAL_LINK_CHARS)
        );
        for bad in [
            "javascript:alert(1)",
            "JAVASCRIPT:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:msgbox(1)",
            "//evil.example/path",
            "https://example.com/a b",
            "https://example.com/a\nb",
            "https://example.com/a\\b",
            "https://example.com/a\u{00a0}b",
            "https://example.com/a\u{0085}b",
            "https://example.com/a\tb",
            "http://",
            "https://",
            "http:///path",
            "https://?q=1",
            "http://:8080/path",
            "ftp://example.com/file",
            "中文链接",
            too_long.as_str(),
        ] {
            assert!(!is_safe_proposal_link(bad), "expected unsafe link: {bad:?}");
        }
    }
}
