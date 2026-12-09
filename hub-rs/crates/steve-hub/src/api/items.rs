//! `/api/items*`.

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use serde_json::{Value, json};

use super::{
    ApiResult, AppState, Ctx, Noun, Patch, check_file_ids, check_len, json_body, objs, ok, ok_true,
    opt_obj, own, str_of, summary,
};
use crate::error::ApiError;
use crate::js;
use crate::wire::core::CreateItem;
use crate::wire::store::{Obj, StoreBackend};

#[derive(serde::Deserialize)]
struct CreateBody {
    goal: String,
    title: Option<String>,
    bot: Option<String>,
    team: Option<String>,
    node: Option<String>,
    #[serde(default)]
    node_tags: Vec<String>,
    #[serde(default)]
    required_specialties: Vec<String>,
    #[serde(default)]
    deps: Vec<String>,
    #[serde(default)]
    relations: Vec<steve_types::ItemRelationInput>,
    #[serde(default)]
    project: Patch<String>,
    mode: Option<String>,
    client_id: Option<String>,
}

#[derive(serde::Deserialize)]
struct DepWaitBody {
    expected_cycle: i64,
    resume: String,
    reason: String,
}

#[derive(serde::Deserialize)]
struct ActionBody {
    action: String,
}

#[derive(serde::Deserialize)]
struct BulkBody {
    ids: Vec<String>,
    op: String,
}

#[derive(serde::Deserialize, serde::Serialize)]
enum Priority {
    #[serde(rename = "high")]
    High,
    #[serde(rename = "medium")]
    Medium,
    #[serde(rename = "low")]
    Low,
}

#[derive(serde::Deserialize)]
struct PatchBody {
    title: Option<String>,
    priority: Option<Priority>,
    #[serde(default)]
    due: Patch<String>,
    star: Option<bool>,
    accept_mode: Option<String>,
    #[serde(default)]
    project_id: Patch<String>,
    tags: Option<Vec<String>>,
}

#[derive(serde::Deserialize)]
struct DesignGateBody {
    on: bool,
}

#[derive(serde::Deserialize)]
struct SupplementBody {
    text: String,
    mode: Option<String>,
    files: Option<Vec<String>>,
}

#[derive(serde::Deserialize)]
struct ReassignBody {
    bot: String,
}

#[derive(serde::Deserialize)]
struct AddDepBody {
    dep: String,
}

/// Maximum target ID length accepted on item relation endpoints (matches item create `deps`).
const MAX_ITEM_RELATION_TARGET_LEN: usize = 80;
/// Maximum character length accepted for an item relation rationale.
const MAX_ITEM_RELATION_REASON_CHARS: usize = 200;

#[derive(serde::Deserialize)]
struct RelationBody {
    target: String,
    kind: steve_types::ItemRelationKind,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(serde::Deserialize)]
struct RetypeRelationBody {
    from_kind: steve_types::ItemRelationKind,
    to_kind: steve_types::ItemRelationKind,
    #[serde(default)]
    direction: Option<steve_types::ItemRelationDirection>,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(serde::Deserialize)]
pub struct RemoveRelationQuery {
    kind: steve_types::ItemRelationKind,
    #[serde(default)]
    direction: Option<steve_types::ItemRelationDirection>,
}

#[derive(serde::Deserialize)]
struct SnoozeBody {
    label: Patch<String>,
    until: Patch<f64>,
}

#[derive(serde::Deserialize)]
struct LifecycleBody {
    command: String,
    expected_cycle: i64,
    expected_revision: i64,
    reason: Option<String>,
    goal: Option<String>,
    #[serde(default)]
    result: Option<Value>,
}

/// `own(c, items.get(id), Noun::Item)` on the read pool.
pub(crate) async fn own_item(st: &AppState, ws: &str, id: &str) -> Result<Obj, ApiError> {
    let (id, ws) = (id.to_string(), ws.to_string());
    st.read(move |r| Ok(own(r.item_get(&id)?, &ws, Noun::Item)?))
        .await
}

async fn own_task_item(st: &AppState, ws: &str, id: &str) -> Result<Obj, ApiError> {
    let item = own_item(st, ws, id).await?;
    if item.get("kind").and_then(Value::as_str) != Some("task") {
        return Err(ApiError::not_found(Noun::Item.missing()));
    }
    Ok(item)
}

pub async fn create(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    let req: CreateBody = json_body(&b)?;
    let mut bad = Vec::new();
    if req.goal.is_empty() {
        bad.push("goal".into());
    }
    if req.team.as_deref().is_some_and(|t| !check_len(t, 1, 64)) {
        bad.push("team".into());
    }
    if req.node.as_deref().is_some_and(|n| !check_len(n, 1, 80)) {
        bad.push("node".into());
    }
    let mut merged_node_tags = Vec::new();
    if req.node_tags.len() > steve_core::gateway::MAX_NODE_TAGS_PER_ITEM {
        bad.push("node_tags".into());
    } else {
        for raw in &req.node_tags {
            let Some(tag) = steve_store::nodes::tag_of(raw) else {
                bad.push("node_tags".into());
                break;
            };
            if !merged_node_tags.contains(&tag) {
                merged_node_tags.push(tag);
            }
        }
    }
    if req.required_specialties.len() > 12
        || req
            .required_specialties
            .iter()
            .any(|s| !check_len(s, 1, 48))
    {
        bad.push("required_specialties".into());
    }
    if req.deps.len() > 200 || req.deps.iter().any(|s| !check_len(s, 1, 80)) {
        bad.push("deps".into());
    }
    if req.relations.len() > steve_types::MAX_ITEM_RELATIONS
        || req.relations.iter().any(|r| {
            !check_len(r.target.as_str(), 1, MAX_ITEM_RELATION_TARGET_LEN)
                || r.reason
                    .as_deref()
                    .is_some_and(|s| s.chars().count() > MAX_ITEM_RELATION_REASON_CHARS)
        })
    {
        bad.push("relations".into());
    }
    let mode = req.mode.unwrap_or_else(|| "start".into());
    if !matches!(mode.as_str(), "start" | "propose") {
        bad.push("mode".into());
    }
    if req
        .client_id
        .as_deref()
        .is_some_and(|id| !check_len(id, 1, 80))
    {
        bad.push("client_id".into());
    }
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }
    let CreateBody {
        goal,
        title,
        bot,
        team,
        node,
        required_specialties,
        deps,
        relations,
        project,
        client_id,
        ..
    } = req;
    let node_tags = merged_node_tags;
    let project = project.into_option();
    // a retry of the same form (`client_id`) gets the item the first request made; the creation
    // runs on even if this request goes away, so it needs its own state
    let (st2, c2) = (st.clone(), c.clone());
    let item = st
        .dedupe
        .once(&c.ws, &c.me, "items", client_id, move || async move {
            create_now(
                &st2,
                &c2,
                goal,
                title,
                bot,
                project,
                mode,
                team,
                deps,
                relations,
                node,
                node_tags,
                required_specialties,
            )
            .await
        })
        .await?;
    ok(item)
}

#[allow(clippy::too_many_arguments)]
async fn create_now(
    st: &AppState,
    c: &Ctx,
    goal: String,
    title: Option<String>,
    bot: Option<String>,
    project: Option<Option<String>>,
    mode: String,
    team: Option<String>,
    mut deps: Vec<String>,
    relations: Vec<steve_types::ItemRelationInput>,
    node: Option<String>,
    node_tags: Vec<String>,
    required_specialties: Vec<String>,
) -> Result<Value, ApiError> {
    for dep in &deps {
        own_task_item(st, &c.ws, dep).await?;
    }
    for rel in &relations {
        own_task_item(st, &c.ws, rel.target.as_str()).await?;
    }
    if let Some(id) = team.as_deref() {
        let store =
            super::bot_dispatch::store(st).ok_or_else(|| ApiError::not_found("Bot Team"))?;
        store
            .read(|db| steve_store::bot_dispatch::selected(db, &c.ws, Some(id)))
            .map_err(|e| match e {
                steve_store::StoreError::NotFound(_) => {
                    ApiError::not_found(steve_i18n::t!("hub.dispatch.not_found"))
                }
                e => ApiError::internal(e.to_string()),
            })?;
    }
    // whatever the user left open (bot, project, title, tags) Steve decides, the same way as in the conversation
    let needs_route = project.is_none() || title.as_deref().is_none_or(str::is_empty);
    let r = if needs_route {
        st.domain
            .route_for_team(&c.ws, &goal, team.as_deref())
            .await?
    } else {
        None
    };
    let mut tag_ids = vec![];
    if let Some(r) = &r {
        let (ws, new) = (c.ws.clone(), r.new_tags.clone());
        let made = st
            .write(move |w| {
                new.iter()
                    .map(|t| {
                        Ok(str_of(
                            &w.tag_create(&ws, &t.name, &t.cat, &t.description, "Steve")?,
                            "id",
                        ))
                    })
                    .collect::<Result<Vec<_>, ApiError>>()
            })
            .await?;
        tag_ids = r.tag_ids.iter().cloned().chain(made).collect();
    }
    let (title, title_fallback) = match title
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
    {
        Some(t) => (t, false),
        None => match r.as_ref().filter(|r| !r.title.trim().is_empty()) {
            Some(route) => (route.title.clone(), route.title_fallback),
            None => (steve_core::thread::fallback_title(&goal), true),
        },
    };
    let project = match project {
        Some(p) => Some(p),
        None if r.as_ref().is_some_and(|r| r.explicit_no_project) => Some(None),
        None => r.as_ref().and_then(|r| r.project.clone()).map(Some),
    };
    // Merge blocking prerequisites BEFORE item creation so a blocked item enters wait state
    // without launching an initial turn that would immediately cancel.
    for rel in &relations {
        if rel.kind == steve_types::ItemRelationKind::Blocks {
            let target = rel.target.as_str().to_owned();
            if !deps.iter().any(|d| d == &target) {
                deps.push(target);
            }
        }
    }
    if let Some(ref route) = r {
        let model_block_targets: Vec<String> = route
            .relations
            .iter()
            .filter(|rel| {
                rel.kind == steve_types::ItemRelationKind::Blocks
                    && !relations.iter().any(|x| x.target.as_str() == rel.item)
                    && !deps.iter().any(|d| d == &rel.item)
            })
            .map(|rel| rel.item.clone())
            .collect();
        if !model_block_targets.is_empty() {
            let ws_check = c.ws.clone();
            let live_targets = st
                .read(move |rd| {
                    let mut valid = Vec::new();
                    for id in model_block_targets {
                        if let Some(row) = rd.item_get(&id)?
                            && row.get("workspace_id").and_then(Value::as_str)
                                == Some(ws_check.as_str())
                            && row.get("kind").and_then(Value::as_str) == Some("task")
                        {
                            valid.push(id);
                        }
                    }
                    Ok(valid)
                })
                .await?;
            for target in live_targets {
                if !deps.iter().any(|d| d == &target) {
                    deps.push(target);
                }
            }
        }
    }
    let item = st
        .domain
        .create_item(CreateItem {
            ws: c.ws.clone(),
            goal,
            title,
            title_fallback,
            bot,
            team,
            node,
            node_tags,
            required_specialties,
            deps,
            project,
            tag_ids,
            source: (
                steve_i18n::t!("hub.item.source_manual"),
                steve_types::ItemSourceKind::Manual,
            ),
            mode,
            actor: c.me.clone(),
            opening: None,
        })
        .await?;
    let created_id = str_of(&item, "id");
    for rel in &relations {
        if rel.target.as_str() == created_id {
            continue;
        }
        st.domain
            .add_item_relation(
                &c.ws,
                &created_id,
                rel.target.as_str(),
                rel.kind,
                rel.reason.as_deref().unwrap_or_default(),
                "structured",
                &c.me,
            )
            .await?;
    }
    if let Some(ref route) = r {
        let model_rels: Vec<(String, steve_types::ItemRelationKind, String, String)> = route
            .relations
            .iter()
            .filter(|rel| {
                rel.item != created_id && !relations.iter().any(|x| x.target.as_str() == rel.item)
            })
            .map(|rel| {
                (
                    rel.item.clone(),
                    rel.kind,
                    rel.why.clone(),
                    "model".to_owned(),
                )
            })
            .collect();
        if !model_rels.is_empty() {
            st.domain
                .apply_item_relations(&c.ws, &created_id, model_rels, &c.me)
                .await?;
        }
    }
    Ok(Value::Object(item))
}

pub async fn get_one(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    let item_obj = own_item(&st, &c.ws, &id).await?;
    let lifecycle = st.domain.lifecycle_view(&id).await?;
    let dependency_wait = st.domain.dependency_get(&id).await?;
    let disk_usage = st.domain.item_disk_usage(&id);
    let relations = if item_obj.get("kind").and_then(Value::as_str) == Some("task") {
        st.domain.item_relations(&c.ws, &id).await?
    } else {
        Vec::new()
    };
    let dispatch = super::bot_dispatch::store(&st).and_then(|s| {
        super::bot_dispatch::item_dispatch(s, &id, &c.ws)
            .inspect_err(|e| tracing::warn!(item = %id, "item dispatch detail unavailable: {e}"))
            .ok()
    });
    st.read(move |r| {
        let i = own(r.item_get(&id)?, &c.ws, Noun::Item)?;
        let source_kind = i
            .get("source")
            .and_then(Value::as_array)
            .and_then(|arr| arr.get(1))
            .and_then(Value::as_str)
            .and_then(|code| code.parse::<steve_types::ItemSourceKind>().ok());
        let mut out = summary(r, i)?;
        let mut text = r
            .item_text(&c.ws, &id)?
            .ok_or_else(|| ApiError::not_found(Noun::Item.missing()))?;
        super::slim::sanitize_item_text_for_display(&mut text, source_kind);
        out.extend(text);
        if let Some(dispatch) = dispatch {
            out.insert("dispatch".into(), dispatch);
        }
        if let Some(usage) = disk_usage {
            out.insert(
                "disk_usage".into(),
                serde_json::to_value(usage).map_err(|e| ApiError::internal(e.to_string()))?,
            );
        }
        if let Some(l) = lifecycle {
            out.insert("lifecycle".into(), l);
        }
        out.insert("dependency_wait".into(), dependency_wait);
        out.insert(
            "relations".into(),
            serde_json::to_value(&relations).map_err(|e| ApiError::internal(e.to_string()))?,
        );
        out.insert("cycles".into(), objs(r.item_cycles(&id)?));
        out.insert("planRounds".into(), objs(r.item_plan_rounds(&id)?));
        let mut timeline = r.timeline_list(&id)?;
        for entry in &mut timeline {
            if let Some(code) = entry.get("code").and_then(Value::as_str) {
                let params = entry.get("params").unwrap_or(&Value::Null);
                if let Some(text) = render_timeline_text(code, params) {
                    entry.insert("text".into(), Value::String(text));
                }
            }
        }
        out.insert("timeline".into(), objs(timeline));
        out.insert("artifacts".into(), objs(r.artifacts_list(&id)?));
        out.insert(
            "artifactRoles".into(),
            Value::Object(r.artifact_roles(&id)?),
        );
        out.insert("annotations".into(), objs(r.annotations_list(&id)?));
        out.insert(
            "decisions".into(),
            serde_json::to_value(r.decision_views_of_item(&c.ws, &id)?)
                .map_err(|e| ApiError::internal(e.to_string()))?,
        );
        out.insert("dependents".into(), json!(r.deps_dependents(&id)?));
        out.insert("thread".into(), r.thread_item(&id)?.unwrap_or(Value::Null));
        let thread_ref = out.get("thread").cloned();
        let goal_ref = out.get("goal").and_then(Value::as_str).map(str::to_owned);
        let (origin, digest_rollup, digest_batch) = resolve_item_detail(
            &r.0,
            &c.ws,
            &id,
            &out,
            thread_ref.as_ref().filter(|v| !v.is_null()),
            goal_ref.as_deref(),
        )?;
        if let Some(origin) = origin {
            out.insert("origin_view".into(), json!(origin));
        }
        if let Some(rollup) = digest_rollup {
            out.insert("digest_rollup".into(), json!(rollup));
        }
        if let Some(batch) = digest_batch {
            out.insert("digest_batch".into(), json!(batch));
        }
        let session_ids: Vec<String> = out
            .get("sessionIds")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let t0 = std::time::Instant::now();
        let session_subtasks = match r.session_subtasks_summaries(&c.ws, &session_ids) {
            Ok(map) => {
                let outcome = if map.values().any(|list| !list.is_empty()) {
                    "ok"
                } else {
                    "empty"
                };
                metrics::histogram!(
                    "steve_item_session_subtasks_read_seconds",
                    "outcome" => outcome
                )
                .record(t0.elapsed().as_secs_f64());
                metrics::counter!(
                    "steve_item_session_subtasks_queries_total",
                    "outcome" => outcome
                )
                .increment(1);
                map
            }
            Err(err) => {
                metrics::histogram!(
                    "steve_item_session_subtasks_read_seconds",
                    "outcome" => "error"
                )
                .record(t0.elapsed().as_secs_f64());
                metrics::counter!(
                    "steve_item_session_subtasks_queries_total",
                    "outcome" => "error"
                )
                .increment(1);
                return Err(err.into());
            }
        };
        out.insert(
            "sessionSubtasks".into(),
            serde_json::to_value(&session_subtasks)
                .map_err(|e| ApiError::internal(e.to_string()))?,
        );
        ok(Value::Object(out))
    })
    .await
}

/// Bounds origin excerpt length in item detail responses without truncating typical user prompts.
const MAX_ORIGIN_TEXT_CHARS: usize = 240;

fn clip_origin_text(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let head: String = trimmed.chars().take(max_chars).collect();
    format!("{head}…")
}

fn resolve_item_detail(
    store: &steve_store::Store,
    ws: &str,
    id: &str,
    item: &Obj,
    thread: Option<&Value>,
    goal: Option<&str>,
) -> std::result::Result<
    (
        Option<steve_types::ItemOriginView>,
        Option<steve_types::DigestRollup>,
        Option<steve_types::DigestBatchSummary>,
    ),
    crate::error::BackendError,
> {
    let created = item.get("created").and_then(Value::as_i64);
    let source_arr = item.get("source").and_then(Value::as_array);
    let source_label = source_arr
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .map(str::to_owned);
    let source_code = source_arr
        .and_then(|a| a.get(1))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let parent_item_id = item
        .get("parent")
        .and_then(|p| p.get("item"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let goal_str = goal.unwrap_or("");
    let thread_origin_msg = thread
        .and_then(|t| t.get("origin_msg"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .and_then(|msg_id| store.messages().get(msg_id).ok().flatten())
        .filter(|m| m.workspace_id == ws);

    store
        .read(|sr| -> steve_store::Result<_> {
            let digest_rollup = steve_digest::rollup::compute_parent(sr, ws, id)?;
            let digest_batch = if digest_rollup.is_none() {
                steve_digest::rollup::compute_child(sr, ws, id)?
            } else {
                None
            };

            let origin = if let Some(ref rollup) = digest_rollup {
                let parent = steve_store::digest::batches_on(sr).parent_by_item(ws, id)?;
                let backlog = parent
                    .as_ref()
                    .map(|p| p.backlog_initial)
                    .unwrap_or(rollup.progress.backlog_initial);
                Some(steve_types::ItemOriginView {
                    kind: "digest_parent".into(),
                    label: steve_i18n::t!("hub.item.origin.digest_parent"),
                    text: steve_i18n::t!(
                        "hub.item.origin.digest_parent_text",
                        name = rollup.schedule_name,
                        day = rollup.local_day,
                        backlog = backlog
                    ),
                    author: None,
                    created,
                    href: Some("#/auto/schedules".into()),
                    schedule_id: Some(rollup.flow_id.clone()),
                    schedule_name: Some(rollup.schedule_name.clone()),
                    backlog_count: Some(backlog),
                    parent_item_id: None,
                    batch_no: None,
                })
            } else if let Some(ref batch) = digest_batch {
                Some(steve_types::ItemOriginView {
                    kind: "digest_batch".into(),
                    label: steve_i18n::t!("hub.item.origin.digest_batch", n = batch.batch_no),
                    text: steve_i18n::t!(
                        "hub.item.origin.digest_batch_text",
                        name = batch.schedule_name,
                        n = batch.batch_no,
                        backlog = batch.backlog_at_start
                    ),
                    author: None,
                    created,
                    href: Some(format!("#/items/{}", batch.parent_item_id)),
                    schedule_id: Some(batch.flow_id.clone()),
                    schedule_name: Some(batch.schedule_name.clone()),
                    backlog_count: Some(batch.backlog_at_start),
                    parent_item_id: Some(batch.parent_item_id.clone()),
                    batch_no: Some(batch.batch_no),
                })
            } else if let Some(ref msg) = thread_origin_msg {
                Some(steve_types::ItemOriginView {
                    kind: "thread".into(),
                    label: steve_i18n::t!("hub.item.origin.thread"),
                    text: clip_origin_text(&msg.text, MAX_ORIGIN_TEXT_CHARS),
                    author: Some(msg.author.clone()),
                    created: Some(msg.created),
                    href: Some(format!("#/?msg={}", msg.id)),
                    schedule_id: None,
                    schedule_name: None,
                    backlog_count: None,
                    parent_item_id: None,
                    batch_no: None,
                })
            } else {
                let flow_runs = steve_store::base::links::Links(sr).destinations(
                    ws,
                    &steve_store::base::ObjRef::new("item", id),
                    "from",
                    "flow_run",
                )?;
                if let Some(run_id) = flow_runs.first()
                    && let Some(run) = steve_store::RunRows(sr).get(run_id)?
                {
                    let sched = steve_store::Schedules(sr).get(&run.flow_id)?;
                    let (kind, label, sched_name) = match &sched {
                        Some(s) => (
                            "schedule".to_owned(),
                            steve_i18n::t!("hub.item.origin.schedule", name = s.name),
                            Some(s.name.clone()),
                        ),
                        None => (
                            "flow".to_owned(),
                            steve_i18n::t!("hub.item.origin.flow"),
                            None,
                        ),
                    };
                    Some(steve_types::ItemOriginView {
                        kind,
                        label,
                        text: clip_origin_text(goal_str, MAX_ORIGIN_TEXT_CHARS),
                        author: None,
                        created: Some(run.started),
                        href: Some(match &sched {
                            Some(_) => "#/auto/schedules".into(),
                            None => format!("#/auto/rule/{}", run.flow_id),
                        }),
                        schedule_id: Some(run.flow_id),
                        schedule_name: sched_name,
                        backlog_count: None,
                        parent_item_id,
                        batch_no: None,
                    })
                } else if let Some(ref pid) = parent_item_id
                    && let Some((parent_title, _)) =
                        steve_store::item_repo::item_brief(sr, ws, pid)?
                {
                    Some(steve_types::ItemOriginView {
                        kind: "subitem".into(),
                        label: steve_i18n::t!("hub.item.origin.subitem"),
                        text: parent_title,
                        author: None,
                        created,
                        href: Some(format!("#/items/{pid}")),
                        schedule_id: None,
                        schedule_name: None,
                        backlog_count: None,
                        parent_item_id: Some(pid.clone()),
                        batch_no: None,
                    })
                } else {
                    let kind = source_code.as_deref().unwrap_or("manual").to_owned();
                    let label = match source_code.as_deref() {
                        Some("chan") => steve_i18n::t!("hub.item.origin.channel"),
                        Some("mail") => steve_i18n::t!("hub.item.origin.mail"),
                        Some("github") => "GitHub".to_owned(),
                        Some("a2a") => steve_i18n::t!("hub.item.origin.a2a"),
                        Some("propose" | "proposal") => steve_i18n::t!("hub.item.origin.proposal"),
                        Some("sched") => source_label
                            .clone()
                            .unwrap_or_else(|| steve_i18n::t!("hub.item.origin.flow")),
                        Some("manual") => steve_i18n::t!("hub.item.origin.manual"),
                        _ => source_label
                            .clone()
                            .unwrap_or_else(|| steve_i18n::t!("hub.item.origin.manual")),
                    };
                    let fallback_text = if !goal_str.trim().is_empty() {
                        clip_origin_text(goal_str, MAX_ORIGIN_TEXT_CHARS)
                    } else {
                        item.get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned()
                    };
                    Some(steve_types::ItemOriginView {
                        kind,
                        label,
                        text: fallback_text,
                        author: None,
                        created,
                        href: None,
                        schedule_id: None,
                        schedule_name: None,
                        backlog_count: None,
                        parent_item_id,
                        batch_no: None,
                    })
                }
            };

            Ok((origin, digest_rollup, digest_batch))
        })
        .map_err(|e| crate::error::BackendError::msg(e.to_string()))
}

pub async fn dependency_get(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    own_item(&st, &c.ws, &id).await?;
    ok(st.domain.dependency_get(&id).await?)
}

pub async fn dependency_wait(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    own_item(&st, &c.ws, &id).await?;
    let req: DepWaitBody = json_body(&b)?;
    let mut bad = Vec::new();
    if req.expected_cycle < 1 {
        bad.push("expected_cycle".into());
    }
    if !matches!(req.resume.as_str(), "automatic" | "notify" | "workspace") {
        bad.push("resume".into());
    }
    if !check_len(&req.reason, 1, 2000) {
        bad.push("reason".into());
    }
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }
    ok(st
        .domain
        .dependency_wait(&id, req.expected_cycle, &req.resume, &req.reason)
        .await?)
}

pub async fn actions(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    own_item(&st, &c.ws, &id).await?;
    let req: ActionBody = json_body(&b)?;
    if !matches!(
        req.action.as_str(),
        "pause" | "resume" | "drop" | "archive" | "unarchive"
    ) {
        return Err(ApiError::Invalid(vec!["action".into()]));
    }
    ok(Value::Object(
        st.domain.item_action(&id, &req.action, &c.me).await?,
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BulkOp {
    Pause,
    Resume,
    Drop,
    Archive,
}

impl BulkOp {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "pause" => Some(Self::Pause),
            "resume" => Some(Self::Resume),
            "drop" => Some(Self::Drop),
            "archive" => Some(Self::Archive),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Drop => "drop",
            Self::Archive => "archive",
        }
    }

    /// Whether `state` (and `archived`) allows this bulk operation under the W3.2 lifecycle.
    fn applies(self, state: &steve_types::ItemState, archived: bool) -> bool {
        use steve_types::{CloseKind, ItemState};
        match self {
            Self::Pause => matches!(
                state,
                ItemState::Ready
                    | ItemState::Active
                    | ItemState::Closing {
                        request: CloseKind::Complete,
                        ..
                    }
            ),
            Self::Resume => matches!(state, ItemState::Paused),
            Self::Drop => matches!(
                state,
                ItemState::Ready
                    | ItemState::Active
                    | ItemState::Paused
                    | ItemState::Closing {
                        request: CloseKind::Complete,
                        ..
                    }
            ),
            Self::Archive => !archived,
        }
    }
}

pub async fn bulk(State(st): State<AppState>, Extension(c): Extension<Ctx>, b: Bytes) -> ApiResult {
    let req: BulkBody = json_body(&b)?;
    let mut bad = Vec::new();
    if !(1..=200).contains(&req.ids.len()) {
        bad.push("ids".into());
    }
    let op = BulkOp::parse(&req.op);
    if op.is_none() {
        bad.push("op".into());
    }
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }
    let ids = req.ids;
    let op = op.unwrap();
    let mut n = 0;
    for id in ids {
        let (ws, i) = (c.ws.clone(), id.clone());
        let Some(item) = st.read(move |r| Ok(r.item_view(&ws, &i)?)).await? else {
            continue;
        };
        if !op.applies(&item.state, item.archived) {
            continue;
        }
        st.domain.item_action(&id, op.as_str(), &c.me).await?;
        n += 1;
    }
    ok(json!({ "n": n }))
}

#[derive(serde::Deserialize)]
struct GoalBody {
    text: String,
    #[serde(default)]
    preserve_untrusted: bool,
}

pub async fn goal(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    own_item(&st, &c.ws, &id).await?;
    let req: GoalBody = json_body(&b)?;
    if req.text.trim().is_empty() {
        return Err(ApiError::Invalid(vec!["text".into()]));
    }
    st.domain
        .revise_goal(&id, &req.text, &c.me, req.preserve_untrusted)
        .await?;
    ok_true()
}

pub async fn patch_one(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    own_item(&st, &c.ws, &id).await?;
    let req: PatchBody = json_body(&b)?;
    let mut bad = Vec::new();
    let mut rest = Obj::new();
    if let Some(t) = req.title {
        let trimmed = t.trim().to_string();
        if trimmed.is_empty() {
            bad.push("title".into());
        } else {
            rest.insert("title".into(), json!(trimmed));
        }
    }
    if let Some(p) = req.priority {
        rest.insert("priority".into(), json!(p));
    }
    if let Some(d) = req.due.into_option() {
        rest.insert("due".into(), json!(d));
    }
    if let Some(s) = req.star {
        rest.insert("star".into(), json!(s));
    }
    if let Some(a) = req.accept_mode {
        if matches!(a.as_str(), "inherit" | "manual" | "auto" | "waived") {
            rest.insert("accept_mode".into(), json!(a));
        } else {
            bad.push("accept_mode".into());
        }
    }
    if let Some(p) = req.project_id.into_option() {
        rest.insert("project_id".into(), json!(p));
    }
    let tags = req.tags;
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }

    st.write(move |r| {
        // re-read under the lock: the TS handler ran all of this synchronously
        let i = own(r.item_get(&id)?, &c.ws, Noun::Item)?;
        let me = c.me.as_str();
        let project_id = rest.get("project_id").cloned();
        if let Some(Value::String(p)) = &project_id
            && !p.is_empty()
        {
            own(r.project_get(p)?, &c.ws, Noun::Project)?;
        }
        // tags first, before anything is written: the store drops other workspaces' tags and refuses
        // (409) a set without exactly one category, so removing the only one or adding a second fails
        let tags = match tags {
            Some(t) => {
                let before = r.tags_of_item(&id)?;
                Some((before, r.tags_set_item(&id, &t)?))
            }
            None => None,
        };
        if let Some(Value::String(t)) = rest.get("title")
            && i.get("title").and_then(Value::as_str) != Some(t)
        {
            add_coded_timeline(
                r,
                &id,
                me,
                "sys",
                None,
                "hub.item.timeline.title_changed",
                &json!({ "t": t }),
            )?;
        }
        if let Some(due) = rest.get("due")
            && Some(due) != i.get("due")
        {
            match due.as_str() {
                Some(d) if !d.is_empty() => add_coded_timeline(
                    r,
                    &id,
                    me,
                    "sys",
                    None,
                    "hub.item.timeline.due_set",
                    &json!({ "d": d }),
                )?,
                _ => add_coded_timeline(
                    r,
                    &id,
                    me,
                    "sys",
                    None,
                    "hub.item.timeline.due_cleared",
                    &json!({}),
                )?,
            };
        }
        let project_changed = project_id
            .as_ref()
            .is_some_and(|p| Some(p) != i.get("project_id"));
        if let Some(p) = project_id.as_ref().filter(|_| project_changed) {
            let name = match p.as_str() {
                Some(pid) if !pid.is_empty() => r.project_get(pid)?.map(|x| str_of(&x, "name")),
                _ => None,
            };
            add_coded_timeline(
                r,
                &id,
                me,
                "sys",
                None,
                "hub.item.timeline.project_changed",
                &json!({ "project": name }),
            )?;
        }
        if let Some((before, kept)) = &tags {
            note_tag_changes(r, &id, me, before, kept)?;
        }
        // a different project only applies from the next session: forget the old directory
        let mut patch = rest;
        if project_changed {
            patch.insert("cwd".into(), Value::Null);
            patch.insert("branch".into(), Value::Null);
        }
        ok(opt_obj(r.item_patch(&id, &patch)?))
    })
    .await
}

fn render_hub_timeline(code: &str, params: &Value) -> Option<String> {
    let s = |k: &str| params.get(k).and_then(Value::as_str).unwrap_or_default();
    Some(match code {
        "hub.item.timeline.title_changed" => {
            steve_i18n::t!("hub.item.timeline.title_changed", t = s("t"))
        }
        "hub.item.timeline.due_set" => steve_i18n::t!("hub.item.timeline.due_set", d = s("d")),
        "hub.item.timeline.due_cleared" => steve_i18n::t!("hub.item.timeline.due_cleared"),
        "hub.item.timeline.project_changed" => {
            let none_name = steve_i18n::t!("hub.item.project_none");
            let project = params
                .get("project")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .unwrap_or(&none_name);
            steve_i18n::t!("hub.item.timeline.project_changed", project = project)
        }
        "hub.item.timeline.kind_changed" => steve_i18n::t!(
            "hub.item.timeline.kind_changed",
            to = s("to"),
            from = s("from")
        ),
        "hub.item.timeline.kind_set" => {
            steve_i18n::t!("hub.item.timeline.kind_set", to = s("to"))
        }
        "hub.item.timeline.kind_cleared" => {
            steve_i18n::t!("hub.item.timeline.kind_cleared", from = s("from"))
        }
        "hub.item.timeline.tags_added" | "hub.item.timeline.tags_removed" => {
            let sep = steve_i18n::t!("hub.store.list_sep");
            let tags = match params.get("tags") {
                Some(Value::Array(items)) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(&sep),
                Some(Value::String(raw)) => raw.clone(),
                _ => String::new(),
            };
            if code == "hub.item.timeline.tags_added" {
                steve_i18n::t!("hub.item.timeline.tags_added", tags = tags)
            } else {
                steve_i18n::t!("hub.item.timeline.tags_removed", tags = tags)
            }
        }
        "hub.item.timeline.design_gate_on" => {
            steve_i18n::t!("hub.item.timeline.design_gate_on")
        }
        "hub.item.timeline.design_gate_off" => {
            steve_i18n::t!("hub.item.timeline.design_gate_off")
        }
        "hub.item.timeline.snooze_set" => {
            steve_i18n::t!("hub.item.timeline.snooze_set", l = s("l"))
        }
        "hub.item.timeline.plugin_install.approved" => steve_i18n::t!(
            "hub.item.timeline.plugin_install.approved",
            store = s("store"),
            plugin = s("plugin"),
            version = s("version"),
        ),
        "hub.item.timeline.plugin_install.failed" => steve_i18n::t!(
            "hub.item.timeline.plugin_install.failed",
            store = s("store"),
            plugin = s("plugin"),
            detail = s("detail"),
        ),
        code if steve_types::PreauthorizedActionClass::from_trace_code(code).is_some() => {
            match steve_types::PreauthorizedActionClass::from_trace_code(code)
                .expect("checked above")
            {
                steve_types::PreauthorizedActionClass::PublicRepoPush => {
                    if s("action") == "push_branch_pr_open_failed" {
                        steve_i18n::t!(
                            "hub.item.timeline.preauthorized.public_repo_push_pr_failed",
                            repo = s("repo"),
                            branch = s("branch"),
                            sha = s("head_sha_short"),
                            error = s("error"),
                        )
                    } else {
                        steve_i18n::t!(
                            "hub.item.timeline.preauthorized.public_repo_push",
                            repo = s("repo"),
                            branch = s("branch"),
                            pr = params.get("pr_number").and_then(Value::as_i64).unwrap_or(0),
                            url = s("pr_url"),
                        )
                    }
                }
                steve_types::PreauthorizedActionClass::PluginRepoMerge => steve_i18n::t!(
                    "hub.item.timeline.preauthorized.plugin_repo_merge",
                    repo = s("repo"),
                    pr = params.get("pr_number").and_then(Value::as_i64).unwrap_or(0),
                    sha = s("head_sha_short"),
                ),
                steve_types::PreauthorizedActionClass::PluginInstall => steve_i18n::t!(
                    "hub.item.timeline.preauthorized.plugin_install",
                    store = s("store"),
                    plugin = s("plugin"),
                    version = s("version"),
                ),
            }
        }
        "hub.session.linked_existing" => steve_i18n::t!("hub.session.linked_existing"),
        _ => return None,
    })
}

pub(crate) fn render_timeline_text(code: &str, params: &Value) -> Option<String> {
    render_hub_timeline(code, params).or_else(|| steve_core::render_worktree_timeline(code, params))
}

pub(crate) fn add_coded_timeline(
    r: &StoreBackend,
    item: &str,
    actor: &str,
    kind: &str,
    session: Option<&str>,
    code: &str,
    params: &Value,
) -> Result<(), ApiError> {
    let fallback = steve_i18n::with(steve_i18n::ZH_CN, || {
        render_timeline_text(code, params).unwrap_or_else(|| code.to_owned())
    });
    r.timeline_add_coded(item, actor, kind, &fallback, session, code, params)?;
    Ok(())
}

/// Describe the validated tag delta after the field/project change notes, in its original order.
fn note_tag_changes(
    r: &StoreBackend,
    id: &str,
    me: &str,
    before: &[String],
    kept: &[String],
) -> Result<(), ApiError> {
    // name and whether it is the category (`kind`); a missing name reads as ""
    let tag = |x: &String| -> Result<(String, bool), ApiError> {
        Ok(r.tag_get(x)?
            .map(|g| (str_of(&g, "name"), str_of(&g, "cat") == "kind"))
            .unwrap_or_default())
    };
    let mut add = vec![];
    let mut rm = vec![];
    let (mut kind_from, mut kind_to) = (None, None);
    for x in kept.iter().filter(|x| !before.contains(x)) {
        match tag(x)? {
            (n, true) => kind_to = Some(n),
            (n, false) => add.push(n),
        }
    }
    for x in before.iter().filter(|x| !kept.contains(x)) {
        match tag(x)? {
            (n, true) => kind_from = Some(n),
            (n, false) => rm.push(n),
        }
    }
    if let Some(to) = kind_to {
        match kind_from {
            Some(from) => add_coded_timeline(
                r,
                id,
                me,
                "me",
                None,
                "hub.item.timeline.kind_changed",
                &json!({ "to": to, "from": from }),
            )?,
            None => add_coded_timeline(
                r,
                id,
                me,
                "me",
                None,
                "hub.item.timeline.kind_set",
                &json!({ "to": to }),
            )?,
        }
    } else if let Some(from) = kind_from {
        add_coded_timeline(
            r,
            id,
            me,
            "me",
            None,
            "hub.item.timeline.kind_cleared",
            &json!({ "from": from }),
        )?;
    }
    if !add.is_empty() {
        add_coded_timeline(
            r,
            id,
            me,
            "me",
            None,
            "hub.item.timeline.tags_added",
            &json!({ "tags": add }),
        )?;
    }
    if !rm.is_empty() {
        add_coded_timeline(
            r,
            id,
            me,
            "me",
            None,
            "hub.item.timeline.tags_removed",
            &json!({ "tags": rm }),
        )?;
    }
    Ok(())
}

/// `PUT /items/{id}/design-gate {on}` (Q1): a delivery of the item waits for the owner to confirm the
/// design before any implementation. Only the instance's owner switches it, from the page or the API;
/// no Bot, MCP tool, or relaxed permission level has a way to write it.
pub async fn design_gate(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    if !super::is_hub_admin(&c) {
        return Err(ApiError::Json(
            403,
            steve_i18n::t!("hub.item.design_gate_owner_only"),
        ));
    }
    let req: DesignGateBody = json_body(&b)?;
    let on = req.on;
    st.write(move |r| {
        let i = own(r.item_get(&id)?, &c.ws, Noun::Item)?;
        if i.get("design_gate").and_then(Value::as_bool) != Some(on) {
            let code = if on {
                "hub.item.timeline.design_gate_on"
            } else {
                "hub.item.timeline.design_gate_off"
            };
            add_coded_timeline(r, &id, &c.me, "me", None, code, &json!({}))?;
        }
        ok(opt_obj(r.item_set_design_gate(&id, on)?))
    })
    .await
}

pub async fn delete_one(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    st.write(move |r| {
        let i = own(r.item_get(&id)?, &c.ws, Noun::Item)?;
        if !js::truthy(i.get("archived")) {
            return Err(ApiError::bad_request(steve_i18n::t!(
                "hub.item.archive_first"
            )));
        }
        r.item_remove(&id)?;
        r.audit(
            &c.me,
            "item.delete",
            &id,
            &json!({}),
            &str_of(&i, "workspace_id"),
        )?;
        ok_true()
    })
    .await
}

pub async fn supplement(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    own_item(&st, &c.ws, &id).await?;
    let req: SupplementBody = json_body(&b)?;
    let mut bad = Vec::new();
    if req.text.is_empty() {
        bad.push("text".into());
    }
    let mode = req.mode.unwrap_or_else(|| "auto".into());
    if !matches!(mode.as_str(), "auto" | "steer" | "new") {
        bad.push("mode".into());
    }
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }
    check_file_ids(&req.files)?;
    let refs = super::files::refs(&st, &c.ws, req.files).await?;
    st.domain
        .supplement(&id, &req.text, &mode, refs, &c.me)
        .await?;
    ok_true()
}

pub async fn deliver(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    own_item(&st, &c.ws, &id).await?;
    st.domain.deliver_queued(&id).await?;
    ok_true()
}

pub async fn reassign(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    own_item(&st, &c.ws, &id).await?;
    let req: ReassignBody = json_body(&b)?;
    ok(Value::Object(
        st.domain.reassign(&id, &req.bot, &c.me).await?,
    ))
}

pub async fn handoff(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    own_item(&st, &c.ws, &id).await?;
    let target = parse_handoff_body(&b)?;
    ok(st.domain.handoff_item(&id, target, &c.me).await?)
}

#[derive(serde::Deserialize)]
struct HandoffBody {
    bot: Option<String>,
    harness: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    #[serde(default)]
    make_bot_default: bool,
}

pub(super) fn parse_handoff_body(b: &Bytes) -> Result<steve_core::HandoffTarget, ApiError> {
    if b.iter().all(|c| c.is_ascii_whitespace()) {
        return Ok(steve_core::HandoffTarget::default());
    }
    let req: HandoffBody = json_body(b)?;
    let mut bad = Vec::new();
    if req.bot.as_deref().is_some_and(|s| !check_len(s, 0, 128)) {
        bad.push("bot".into());
    }
    if req.harness.as_deref().is_some_and(|s| !check_len(s, 0, 64)) {
        bad.push("harness".into());
    }
    if req.model.as_deref().is_some_and(|s| !check_len(s, 0, 200)) {
        bad.push("model".into());
    }
    if req.effort.as_deref().is_some_and(|s| !check_len(s, 0, 32)) {
        bad.push("effort".into());
    }
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }
    let clean = |s: Option<String>| s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let effort = match clean(req.effort) {
        None => None,
        Some(raw) => match steve_types::ReasoningEffort::parse(&raw) {
            Some(e) => Some(e),
            None => return Err(ApiError::Invalid(vec!["effort".into()])),
        },
    };
    Ok(steve_core::HandoffTarget {
        bot: clean(req.bot),
        harness: clean(req.harness),
        model: clean(req.model),
        effort,
        make_bot_default: req.make_bot_default,
    })
}

pub async fn add_dep(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    own_item(&st, &c.ws, &id).await?;
    let req: AddDepBody = json_body(&b)?;
    own_item(&st, &c.ws, &req.dep).await?;
    st.domain.add_dep(&id, &req.dep, &c.me).await?;
    ok_true()
}

pub async fn rm_dep(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path((id, dep)): Path<(String, String)>,
) -> ApiResult {
    own_item(&st, &c.ws, &id).await?;
    st.domain.rm_dep(&id, &dep, &c.me).await?;
    ok_true()
}

pub async fn add_relation(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    own_task_item(&st, &c.ws, &id).await?;
    let req: RelationBody = json_body(&b)?;
    let target = req.target.trim().to_string();
    if !check_len(&target, 1, MAX_ITEM_RELATION_TARGET_LEN) {
        return Err(ApiError::Invalid(vec!["target".into()]));
    }
    if req
        .reason
        .as_deref()
        .is_some_and(|s| s.chars().count() > MAX_ITEM_RELATION_REASON_CHARS)
    {
        return Err(ApiError::Invalid(vec!["reason".into()]));
    }
    own_task_item(&st, &c.ws, &target).await?;
    st.domain
        .add_item_relation(
            &c.ws,
            &id,
            &target,
            req.kind,
            req.reason.as_deref().unwrap_or_default(),
            "manual",
            &c.me,
        )
        .await?;
    ok_true()
}

pub async fn retype_relation(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path((id, target)): Path<(String, String)>,
    b: Bytes,
) -> ApiResult {
    own_task_item(&st, &c.ws, &id).await?;
    own_task_item(&st, &c.ws, &target).await?;
    let req: RetypeRelationBody = json_body(&b)?;
    if req
        .reason
        .as_deref()
        .is_some_and(|s| s.chars().count() > MAX_ITEM_RELATION_REASON_CHARS)
    {
        return Err(ApiError::Invalid(vec!["reason".into()]));
    }
    st.domain
        .retype_item_relation(
            &c.ws,
            &id,
            &target,
            req.from_kind,
            req.to_kind,
            req.direction
                .unwrap_or(steve_types::ItemRelationDirection::Outgoing),
            req.reason,
            &c.me,
        )
        .await?;
    ok_true()
}

pub async fn rm_relation(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path((id, target)): Path<(String, String)>,
    Query(q): Query<RemoveRelationQuery>,
) -> ApiResult {
    own_task_item(&st, &c.ws, &id).await?;
    own_task_item(&st, &c.ws, &target).await?;
    st.domain
        .remove_item_relation(
            &c.ws,
            &id,
            &target,
            q.kind,
            q.direction
                .unwrap_or(steve_types::ItemRelationDirection::Outgoing),
            &c.me,
        )
        .await?;
    ok_true()
}

pub async fn snooze(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    own_item(&st, &c.ws, &id).await?;
    let req: SnoozeBody = json_body(&b)?;
    let label = req.label.into_option().flatten();
    let until = req.until.into_option().flatten();
    st.write(move |r| {
        let snooze = match (&label, until) {
            (Some(l), Some(u)) if !l.is_empty() && u != 0.0 => {
                json!({ "label": l, "until": super::misc::js_num(u) })
            }
            _ => Value::Null,
        };
        let mut p = Obj::new();
        p.insert("snooze".into(), snooze);
        r.item_patch(&id, &p)?;
        if let Some(l) = label.filter(|l| !l.is_empty()) {
            add_coded_timeline(
                r,
                &id,
                &c.me,
                "me",
                None,
                "hub.item.timeline.snooze_set",
                &json!({ "l": l }),
            )?;
        }
        ok_true()
    })
    .await
}

/// `GET /api/items/:id/panels`: every module's sidebar panels for the item (`[]` without modules).
pub async fn panels(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    own_item(&st, &c.ws, &id).await?;
    let Some(m) = st.modules.clone() else {
        return ok(json!([]));
    };
    let r = m
        .blocking(move |m| steve_modules::panels::panels(m, &c.ws, &c.me, &id))
        .await;
    Ok(match r {
        Ok(p) => {
            crate::error::json_response(200, &serde_json::to_value(p).unwrap_or_else(|_| json!([])))
        }
        Err(e) => axum::response::IntoResponse::into_response(e),
    })
}

/// `POST /api/items/:id/panels/:panel/actions/:action`: the panel's provider runs the action.
pub async fn panel_action(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path((id, panel, action)): Path<(String, String, String)>,
) -> ApiResult {
    own_item(&st, &c.ws, &id).await?;
    let Some(m) = st.modules.clone() else {
        return Err(ApiError::not_found(steve_i18n::t!("hub.not_found.panel")));
    };
    let caller = steve_modules::Caller {
        ws: c.ws.clone(),
        me: c.me.clone(),
    };
    Ok(
        match steve_modules::panels::action(&m, &caller, &id, &panel, &action).await {
            Ok(o) => {
                crate::error::json_response(200, &serde_json::to_value(o).unwrap_or(Value::Null))
            }
            Err(e) => axum::response::IntoResponse::into_response(e),
        },
    )
}

/// `POST /items/:id/lifecycle {command, expected_cycle, expected_revision, reason?, goal?}`:
/// `200 {item}`; `409 {error, lifecycle}` when the item changed or the phase
/// does not allow the command.
pub async fn lifecycle(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    b: Bytes,
) -> ApiResult {
    own_item(&st, &c.ws, &id).await?;
    let req: LifecycleBody = json_body(&b)?;
    let mut bad = Vec::new();
    if !matches!(
        req.command.as_str(),
        "accept" | "finish" | "cancel" | "fail" | "new_cycle"
    ) {
        bad.push("command".into());
    }
    if req.expected_cycle < 1 {
        bad.push("expected_cycle".into());
    }
    if req.expected_revision < 0 {
        bad.push("expected_revision".into());
    }
    if !bad.is_empty() {
        return Err(ApiError::Invalid(bad));
    }
    let LifecycleBody {
        command,
        expected_cycle: cycle,
        expected_revision: revision,
        reason,
        goal,
        result,
    } = req;
    if command == "finish" && !super::is_hub_admin(&c) {
        return Err(ApiError::Json(
            403,
            steve_i18n::t!("hub.item.finish_owner_only"),
        ));
    }
    match st
        .domain
        .lifecycle_command(&id, &command, cycle, revision, reason, goal, result, &c.me)
        .await
    {
        Ok(_) => {}
        Err(e) if e.status == 409 => {
            let l = st.domain.lifecycle_view(&id).await?.unwrap_or(Value::Null);
            return Ok(crate::error::json_response(
                409,
                &json!({"error": e.message, "lifecycle": l}),
            ));
        }
        Err(e) => return Err(e.into()),
    }
    let lifecycle = st.domain.lifecycle_view(&id).await?;
    st.read(move |r| {
        let i = own(r.item_get(&id)?, &c.ws, Noun::Item)?;
        let mut out = summary(r, i)?;
        if let Some(l) = lifecycle {
            out.insert("lifecycle".into(), l);
        }
        ok(json!({ "item": Value::Object(out) }))
    })
    .await
}

#[cfg(test)]
mod dependency_text_tests {
    use super::*;

    #[test]
    fn bulk_op_matches_typed_item_state() {
        use steve_types::{CloseKind, ClosedBy, ItemOutcome, ItemState};

        let cases = [
            (ItemState::Ready, (true, false, true)),
            (ItemState::Active, (true, false, true)),
            (ItemState::Paused, (false, true, true)),
            (
                ItemState::Closing {
                    request: CloseKind::Complete,
                    waits: vec![],
                },
                (true, false, true),
            ),
            (
                ItemState::Closing {
                    request: CloseKind::Cancel,
                    waits: vec![],
                },
                (false, false, false),
            ),
            (
                ItemState::Closing {
                    request: CloseKind::Fail,
                    waits: vec![],
                },
                (false, false, false),
            ),
            (
                ItemState::Closed {
                    outcome: ItemOutcome::Finished,
                    by: ClosedBy::Owner,
                },
                (false, false, false),
            ),
            (
                ItemState::Closed {
                    outcome: ItemOutcome::Cancelled,
                    by: ClosedBy::Owner,
                },
                (false, false, false),
            ),
            (
                ItemState::Closed {
                    outcome: ItemOutcome::Failed,
                    by: ClosedBy::Rule,
                },
                (false, false, false),
            ),
        ];
        for (state, (pause, resume, drop)) in cases {
            assert_eq!(BulkOp::Pause.applies(&state, false), pause, "{state:?}");
            assert_eq!(BulkOp::Resume.applies(&state, false), resume, "{state:?}");
            assert_eq!(BulkOp::Drop.applies(&state, false), drop, "{state:?}");
            assert!(BulkOp::Archive.applies(&state, false));
            assert!(!BulkOp::Archive.applies(&state, true));
        }
    }
}

/// Maximum UTF-8 scalar characters kept in `ItemWorkflowCall.prompt_preview`.
const ITEM_WORKFLOW_PROMPT_PREVIEW_CHARS: usize = 160;
/// Maximum UTF-8 scalar characters kept in `ItemWorkflowCall.result_preview` / `ItemWorkflowRun.result_preview`.
const ITEM_WORKFLOW_RESULT_PREVIEW_CHARS: usize = 320;
/// Maximum UTF-8 scalar characters kept in `ItemWorkflowAttempt.child_progress`.
const ITEM_WORKFLOW_PROGRESS_PREVIEW_CHARS: usize = 200;

fn clip_preview(text: &str, max_chars: usize) -> String {
    let single = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.chars().count() <= max_chars {
        return single;
    }
    let mut out: String = single.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[derive(serde::Deserialize)]
struct WfResultEnvelope {
    #[serde(default)]
    approved: Option<bool>,
    #[serde(default)]
    summary: Option<String>,
}

fn summarize_wf_result_json(raw: &str, max_chars: usize) -> (Option<String>, Option<bool>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        let preview = clip_preview(trimmed, max_chars);
        return ((!preview.is_empty()).then_some(preview), None);
    };
    if let Value::Object(ref map) = val
        && let Ok(env) = serde_json::from_value::<WfResultEnvelope>(val.clone())
    {
        let preview = env
            .summary
            .as_deref()
            .map(|s| clip_preview(s, max_chars))
            .filter(|p| !p.is_empty())
            .or_else(|| {
                (!map.is_empty())
                    .then(|| {
                        serde_json::to_string(&val)
                            .ok()
                            .map(|s| clip_preview(&s, max_chars))
                            .unwrap_or_default()
                    })
                    .filter(|p| !p.is_empty())
            });
        return (preview, env.approved);
    }
    let preview = match &val {
        Value::Null => None,
        Value::String(s) => {
            let p = clip_preview(s, max_chars);
            (!p.is_empty()).then_some(p)
        }
        _ => {
            let p = clip_preview(&val.to_string(), max_chars);
            (!p.is_empty()).then_some(p)
        }
    };
    (preview, None)
}

fn map_wf_snapshot(
    snap: steve_core::WfRunSnapshot,
    children: &std::collections::HashMap<String, crate::wire::store::WorkflowChildSummary>,
) -> steve_types::ItemWorkflowRun {
    use steve_store::workflow_runs as sw;
    use steve_types as st;

    let status = match snap.run.status {
        sw::WfRunStatus::Running => st::ItemWorkflowRunStatus::Running,
        sw::WfRunStatus::Paused => st::ItemWorkflowRunStatus::Paused,
        sw::WfRunStatus::Completed => st::ItemWorkflowRunStatus::Completed,
        sw::WfRunStatus::Failed => st::ItemWorkflowRunStatus::Failed,
        sw::WfRunStatus::Cancelled => st::ItemWorkflowRunStatus::Cancelled,
        sw::WfRunStatus::Superseded => st::ItemWorkflowRunStatus::Superseded,
    };
    let pause_reason = snap.run.pause_reason_code.map(|r| match r {
        sw::WfPauseReason::ScriptFault => st::ItemWorkflowPauseReason::ScriptFault,
        sw::WfPauseReason::InfrastructureFault => st::ItemWorkflowPauseReason::InfrastructureFault,
        sw::WfPauseReason::NonDeterministicReplay => {
            st::ItemWorkflowPauseReason::NonDeterministicReplay
        }
        sw::WfPauseReason::BudgetExhausted => st::ItemWorkflowPauseReason::BudgetExhausted,
        sw::WfPauseReason::PlacementBlocked => st::ItemWorkflowPauseReason::PlacementBlocked,
        sw::WfPauseReason::ReviewGateBlocked => st::ItemWorkflowPauseReason::ReviewGateBlocked,
        sw::WfPauseReason::OwnerPaused => st::ItemWorkflowPauseReason::OwnerPaused,
        sw::WfPauseReason::CoordinatorPaused => st::ItemWorkflowPauseReason::CoordinatorPaused,
    });
    let review_gate = match snap.review_gate {
        sw::ReviewGateVerdict::NotRequired => st::ItemWorkflowReviewGate::NotRequired,
        sw::ReviewGateVerdict::Verified { review_call_id } => {
            st::ItemWorkflowReviewGate::Verified { review_call_id }
        }
        sw::ReviewGateVerdict::Blocked { reason } => st::ItemWorkflowReviewGate::Blocked {
            reason: match reason {
                sw::ReviewGateFailure::MissingReview => {
                    st::ItemWorkflowReviewGateFailure::MissingReview
                }
                sw::ReviewGateFailure::NotApproved => {
                    st::ItemWorkflowReviewGateFailure::NotApproved
                }
                sw::ReviewGateFailure::SameBotAsWorker { bot_id } => {
                    st::ItemWorkflowReviewGateFailure::SameBotAsWorker { bot_id }
                }
                sw::ReviewGateFailure::StaleReview {
                    review_dispatched_revision,
                    latest_work_settled_revision,
                } => st::ItemWorkflowReviewGateFailure::StaleReview {
                    review_dispatched_revision,
                    latest_work_settled_revision,
                },
                sw::ReviewGateFailure::ActiveWorkRemaining => {
                    st::ItemWorkflowReviewGateFailure::ActiveWorkRemaining
                }
            },
        },
    };
    let calls = snap
        .calls
        .into_iter()
        .map(|c| {
            let (result_preview, approved) = c
                .result_json
                .as_deref()
                .map(|raw| summarize_wf_result_json(raw, ITEM_WORKFLOW_RESULT_PREVIEW_CHARS))
                .unwrap_or((None, None));
            st::ItemWorkflowCall {
                id: c.id,
                phase: c.phase,
                title: c.title,
                prompt_preview: clip_preview(&c.prompt, ITEM_WORKFLOW_PROMPT_PREVIEW_CHARS),
                occurrence: c.occurrence,
                is_review: c.is_review,
                mutex_key: c.mutex_key,
                status: match c.status {
                    sw::WfCallStatus::Queued => st::ItemWorkflowCallStatus::Queued,
                    sw::WfCallStatus::Dispatched => st::ItemWorkflowCallStatus::Dispatched,
                    sw::WfCallStatus::Completed => st::ItemWorkflowCallStatus::Completed,
                    sw::WfCallStatus::Failed => st::ItemWorkflowCallStatus::Failed,
                    sw::WfCallStatus::Cancelled => st::ItemWorkflowCallStatus::Cancelled,
                },
                result_preview,
                review_approved: c.is_review.then_some(approved).flatten(),
                git_head: c.git_head,
                settled_at_revision: c.settled_at_revision,
                created_at: c.created_at,
                updated_at: c.updated_at,
            }
        })
        .collect();
    let attempts = snap
        .attempts
        .into_iter()
        .map(|a| {
            let child = a.child_item_id.as_deref().and_then(|cid| children.get(cid));
            st::ItemWorkflowAttempt {
                id: a.id,
                call_id: a.call_id,
                attempt_no: a.attempt_no,
                child_item_id: a.child_item_id,
                child_title: child.map(|ch| ch.title.clone()),
                child_progress: child
                    .and_then(|ch| ch.progress.as_deref())
                    .map(|p| clip_preview(p, ITEM_WORKFLOW_PROGRESS_PREVIEW_CHARS))
                    .filter(|p| !p.is_empty()),
                child_plan_done: child.and_then(|ch| ch.plan_done),
                child_plan_total: child.and_then(|ch| ch.plan_total),
                bot_id: a.bot_id,
                harness: a.harness,
                model: a.model,
                status: match a.status {
                    sw::WfAttemptStatus::Blocked => st::ItemWorkflowAttemptStatus::Blocked,
                    sw::WfAttemptStatus::Dispatched => st::ItemWorkflowAttemptStatus::Dispatched,
                    sw::WfAttemptStatus::Closing => st::ItemWorkflowAttemptStatus::Closing,
                    sw::WfAttemptStatus::Succeeded => st::ItemWorkflowAttemptStatus::Succeeded,
                    sw::WfAttemptStatus::Failed => st::ItemWorkflowAttemptStatus::Failed,
                    sw::WfAttemptStatus::Cancelled => st::ItemWorkflowAttemptStatus::Cancelled,
                },
                error_code: a.error_code,
                error_message: a.error_message,
                created_at: a.created_at,
                settled_at: a.settled_at,
                child_sessions: child
                    .map(|ch| ch.child_sessions.clone())
                    .unwrap_or_default(),
            }
        })
        .collect();
    let (run_result_preview, _) = snap
        .run
        .result_json
        .as_deref()
        .map(|raw| summarize_wf_result_json(raw, ITEM_WORKFLOW_RESULT_PREVIEW_CHARS))
        .unwrap_or((None, None));

    st::ItemWorkflowRun {
        id: snap.run.id,
        parent_item_id: snap.run.parent_item_id,
        parent_cycle: snap.run.parent_cycle,
        goal_version: snap.run.goal_version,
        status,
        pause_reason,
        active_script_version: snap.run.active_script_version,
        run_revision: snap.run.run_revision,
        single_session_override: snap.run.single_session_override,
        review_verified_call_id: snap.run.review_verified_call_id,
        cycle_attempts_used: snap.cycle_attempts_used,
        cycle_attempts_limit: snap.cycle_attempts_limit,
        script_versions_used: snap.script_versions_used,
        script_versions_limit: snap.script_versions_limit,
        review_gate,
        decision_id: snap.decision_id,
        result_preview: run_result_preview,
        created_at: snap.run.created_at,
        updated_at: snap.run.updated_at,
        calls,
        attempts,
    }
}

fn de_query_flag<'de, D>(de: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    let raw = Option::<String>::deserialize(de)?;
    Ok(matches!(
        raw.as_deref().map(str::trim),
        Some("1" | "true" | "yes")
    ))
}

#[derive(serde::Deserialize, Default)]
pub struct GitRefreshQuery {
    #[serde(default, deserialize_with = "de_query_flag")]
    pub refresh: bool,
}

#[derive(serde::Deserialize)]
pub struct GitFileDiffQuery {
    pub path: String,
    #[serde(default)]
    pub old_path: Option<String>,
}

fn item_git_status_label(status: steve_types::ItemGitStatus) -> &'static str {
    match status {
        steve_types::ItemGitStatus::Ready => "ready",
        steve_types::ItemGitStatus::NoWorkspace => "no_workspace",
        steve_types::ItemGitStatus::NoRepo => "no_repo",
        steve_types::ItemGitStatus::NoBranch => "no_branch",
        steve_types::ItemGitStatus::Offline => "offline",
        steve_types::ItemGitStatus::NodeOutdated => "node_outdated",
        steve_types::ItemGitStatus::Unavailable => "unavailable",
    }
}

fn item_git_diff_status_label(status: steve_types::ItemGitFileDiffStatus) -> &'static str {
    match status {
        steve_types::ItemGitFileDiffStatus::Ready => "ready",
        steve_types::ItemGitFileDiffStatus::NotFound => "not_found",
        steve_types::ItemGitFileDiffStatus::NoWorkspace => "no_workspace",
        steve_types::ItemGitFileDiffStatus::NoRepo => "no_repo",
        steve_types::ItemGitFileDiffStatus::NoBranch => "no_branch",
        steve_types::ItemGitFileDiffStatus::Offline => "offline",
        steve_types::ItemGitFileDiffStatus::NodeOutdated => "node_outdated",
        steve_types::ItemGitFileDiffStatus::Unavailable => "unavailable",
    }
}

async fn load_item_git_meta(
    st: &AppState,
    id: &str,
    ws: &str,
) -> Result<super::outputs::node::ItemGitMeta, ApiError> {
    let (item_id, ws_id) = (id.to_string(), ws.to_string());
    st.read(move |r| {
        let i = own(r.item_get(&item_id)?, &ws_id, Noun::Item)?;
        let opt = |k: &str| {
            i.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        Ok(super::outputs::node::ItemGitMeta {
            ws: ws_id,
            branch: opt("branch"),
            project_id: opt("project_id"),
            worktree_hint: opt("cwd").map(|p| super::outputs::home_tilde(std::path::Path::new(&p))),
        })
    })
    .await
}

pub async fn workflow(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> Result<axum::Json<steve_types::ItemWorkflowResponse>, ApiError> {
    let t0 = std::time::Instant::now();
    own_item(&st, &c.ws, &id).await?;
    let res = load_workflow_response(&st, &c.ws, &id).await;
    match res {
        Ok(resp) => {
            let outcome = if resp.run.is_some() { "ok" } else { "empty" };
            metrics::histogram!(
                "steve_item_workbench_read_seconds",
                "kind" => "workflow",
                "outcome" => outcome,
                "status" => outcome
            )
            .record(t0.elapsed().as_secs_f64());
            Ok(axum::Json(resp))
        }
        Err(e) => {
            metrics::histogram!(
                "steve_item_workbench_read_seconds",
                "kind" => "workflow",
                "outcome" => "error",
                "status" => "error"
            )
            .record(t0.elapsed().as_secs_f64());
            Err(e)
        }
    }
}

async fn load_workflow_response(
    st: &AppState,
    ws: &str,
    id: &str,
) -> Result<steve_types::ItemWorkflowResponse, ApiError> {
    let Some(snap) = st.domain.item_workflow_snapshot(id).await? else {
        return Ok(steve_types::ItemWorkflowResponse { run: None });
    };
    let child_ids: Vec<String> = snap
        .attempts
        .iter()
        .filter_map(|a| a.child_item_id.clone())
        .collect();
    let children = if child_ids.is_empty() {
        std::collections::HashMap::new()
    } else {
        let ws = ws.to_string();
        st.read(move |r| Ok(r.workflow_child_summaries(&ws, &child_ids)?))
            .await?
    };
    Ok(steve_types::ItemWorkflowResponse {
        run: Some(map_wf_snapshot(snap, &children)),
    })
}

pub async fn git(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    Query(q): Query<GitRefreshQuery>,
) -> Result<axum::Json<steve_types::ItemGitResponse>, ApiError> {
    let t0 = std::time::Instant::now();
    let meta = load_item_git_meta(&st, &id, &c.ws).await?;
    match super::outputs::node::item_git(&st, &id, meta, q.refresh).await {
        Ok(resp) => {
            let outcome = match resp.status {
                steve_types::ItemGitStatus::Ready => "ok",
                steve_types::ItemGitStatus::NoWorkspace
                | steve_types::ItemGitStatus::NoRepo
                | steve_types::ItemGitStatus::NoBranch => "empty",
                steve_types::ItemGitStatus::Offline
                | steve_types::ItemGitStatus::NodeOutdated
                | steve_types::ItemGitStatus::Unavailable => "degraded",
            };
            metrics::histogram!(
                "steve_item_workbench_read_seconds",
                "kind" => "git",
                "outcome" => outcome,
                "status" => item_git_status_label(resp.status)
            )
            .record(t0.elapsed().as_secs_f64());
            Ok(axum::Json(resp))
        }
        Err(e) => {
            metrics::histogram!(
                "steve_item_workbench_read_seconds",
                "kind" => "git",
                "outcome" => "error",
                "status" => "error"
            )
            .record(t0.elapsed().as_secs_f64());
            Err(e)
        }
    }
}

pub async fn git_diff(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
    Query(q): Query<GitFileDiffQuery>,
) -> Result<axum::Json<steve_types::ItemGitFileDiffResponse>, ApiError> {
    let t0 = std::time::Instant::now();
    let trimmed = q.path.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request("invalid diff path"));
    }
    let rel_path = steve_node_api::RelPath::new(trimmed)
        .map_err(|_| ApiError::bad_request("invalid diff path"))?;
    let rel_old_path = match q
        .old_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(old) => Some(
            steve_node_api::RelPath::new(old)
                .map_err(|_| ApiError::bad_request("invalid old_path"))?,
        ),
        None => None,
    };
    let meta = load_item_git_meta(&st, &id, &c.ws).await?;
    match super::outputs::node::item_git_diff(&st, &id, meta, rel_path, rel_old_path).await {
        Ok(resp) => {
            let outcome = match resp.status {
                steve_types::ItemGitFileDiffStatus::Ready => "ok",
                steve_types::ItemGitFileDiffStatus::NotFound
                | steve_types::ItemGitFileDiffStatus::NoWorkspace
                | steve_types::ItemGitFileDiffStatus::NoRepo
                | steve_types::ItemGitFileDiffStatus::NoBranch => "empty",
                steve_types::ItemGitFileDiffStatus::Offline
                | steve_types::ItemGitFileDiffStatus::NodeOutdated
                | steve_types::ItemGitFileDiffStatus::Unavailable => "degraded",
            };
            metrics::histogram!(
                "steve_item_workbench_read_seconds",
                "kind" => "git_diff",
                "outcome" => outcome,
                "status" => item_git_diff_status_label(resp.status)
            )
            .record(t0.elapsed().as_secs_f64());
            Ok(axum::Json(resp))
        }
        Err(e) => {
            metrics::histogram!(
                "steve_item_workbench_read_seconds",
                "kind" => "git_diff",
                "outcome" => "error",
                "status" => "error"
            )
            .record(t0.elapsed().as_secs_f64());
            Err(e)
        }
    }
}

/// Reclaim build artifacts inside one item's worktree and/or scratch directory while keeping source and deliverables.
#[allow(clippy::result_large_err)]
pub async fn reclaim_artifacts(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(id): Path<String>,
) -> ApiResult {
    own_item(&st, &c.ws, &id).await?;
    if steve_store::base::Viewer::bare(&c.ws, &c.me).is_service() {
        return Err(ApiError::Json(
            403,
            steve_i18n::t!("hub.item.reclaim_owner_only"),
        ));
    }
    let (ws, me) = (c.ws.clone(), c.me.clone());
    let allowed = st
        .read(move |r| {
            r.0.read(|tx| {
                Ok::<_, steve_store::StoreError>(
                    steve_store::Members::new(tx).is_owner(&ws, &me)?
                        || super::is_hub_admin_in_db(tx, &me)?,
                )
            })
            .map_err(|e| ApiError::internal(e.to_string()))
        })
        .await?;
    if !allowed {
        return Err(ApiError::Json(
            403,
            steve_i18n::t!("hub.item.reclaim_owner_only"),
        ));
    }
    ok(st.domain.reclaim_item_artifacts(&id, &c.me).await?)
}

/// Routes mounted behind the shared API login and body-limit layers.
pub(crate) fn routes() -> axum::Router<super::AppState> {
    use super::*;
    Router::new()
        .route("/items", post(items::create))
        .route("/items/bulk", post(items::bulk))
        .route(
            "/items/{id}",
            get(items::get_one)
                .patch(items::patch_one)
                .delete(items::delete_one),
        )
        .route("/items/{id}/workflow", get(items::workflow))
        .route("/items/{id}/git", get(items::git))
        .route("/items/{id}/git/diff", get(items::git_diff))
        .route("/items/{id}/actions", post(items::actions))
        .route(
            "/items/{id}/reclaim-artifacts",
            post(items::reclaim_artifacts),
        )
        .route("/items/{id}/lifecycle", post(items::lifecycle))
        .route(
            "/items/{id}/dependency-wait",
            get(items::dependency_get).post(items::dependency_wait),
        )
        .route("/items/{id}/design-gate", put(items::design_gate))
        .route("/items/{id}/goal", post(items::goal))
        .route("/items/{id}/supplement", post(items::supplement))
        .route("/items/{id}/deliver", post(items::deliver))
        .route("/items/{id}/reassign", post(items::reassign))
        .route("/items/{id}/handoff", post(items::handoff))
        .route("/items/{id}/deps", post(items::add_dep))
        .route("/items/{id}/deps/{dep}", delete(items::rm_dep))
        .route("/items/{id}/relations", post(items::add_relation))
        .route(
            "/items/{id}/relations/{target}",
            patch(items::retype_relation).delete(items::rm_relation),
        )
        .route("/items/{id}/snooze", post(items::snooze))
        .route("/items/{id}/panels", get(items::panels))
        .route(
            "/items/{id}/panels/{panel}/actions/{action}",
            post(items::panel_action),
        )
}
