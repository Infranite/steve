//! Single-task execution: deterministic rules first (zero router calls), bounded router call for
//! ambiguous messages, capability preflight (zero tool-less probe calls), and atomic fenced commit.

use super::decide::{self, DecideCtx};
use super::handoff;
use super::offer::{
    OfferAction, OfferActionSource, OfferBatchItem, OfferOverride, ThreadItem, confirms,
    open_offers_of,
};
use super::project_infer::{self, ProjectCandidate, ProjectMatch};
use super::research::SYSTEM;
use super::title;
use super::{
    AT, Conv, SayTo, Steps, Stop, lock, record_route_metric, record_route_ref_rejected,
    record_route_split_tasks, route_step, stamp_route_step,
};
use crate::Core;
use crate::error::{CoreError, Result};
use crate::gateway::{ActiveOfferContext, Offer, OfferReply, Route, RouteRelation, Said};
use crate::repo::FileRef;
use crate::util::{js_head, now};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::{LazyLock, Mutex};
use steve_modules::contacts::item_people::Mention;
use steve_store::{CommitOutcome, CommitReplyInput, ReceiptDispatch, ThreadTask, thread};
use steve_types::{ItemRelationKind, ThreadRef, ThreadRouteDelivery, ThreadRouteRefSource};

/// “别建事项，直接在这告诉我”: a spoken correction back into the conversation.
pub(super) static TO_INLINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"别建|不用建|不要建|不建事项|别做成|不用做成|直接(在这里?|在对话里)?(告诉|说|讲|回答)|在这里?(告诉|说|讲|回答)")
        .expect("valid regex")
});

const REROUTE_WINDOW: i64 = 10 * 60 * 1000;

/// Maximum retries when the thread router returns unusable (malformed/invalid) output.
/// One retry recovers occasional bad JSON without hiding persistent failures or stalling turns.
const ROUTE_UNUSABLE_OUTPUT_MAX_RETRIES: u32 = 1;
/// Maximum retries when a tool-less router call fails with `GatewayError::NeedsTools`.
/// One deterministic retry (preferring an alternate model if available, plus an explicit tool-ban
/// reminder) recovers occasional model slips without looping or falling back to research.
const ROUTE_NEEDS_TOOLS_MAX_RETRIES: u32 = 1;

fn structured_relations(
    refs: &[ThreadRef],
    skip: &[String],
) -> Vec<(String, ItemRelationKind, String, String)> {
    let mut out = Vec::new();
    for r in refs {
        let ThreadRef::Item {
            id, relation, why, ..
        } = r;
        let id_str = id.as_str();
        if skip.iter().any(|s| s == id_str) {
            continue;
        }
        let kind = relation.unwrap_or(ItemRelationKind::Relates);
        if !out
            .iter()
            .any(|(t, _, _, _): &(String, _, _, _)| t == id_str)
        {
            out.push((
                id_str.to_owned(),
                kind,
                why.as_deref().unwrap_or_default().trim().to_owned(),
                "structured".to_string(),
            ));
        }
    }
    out
}

fn merge_item_relations(
    structured: &[(String, ItemRelationKind, String, String)],
    model: &[RouteRelation],
) -> Vec<(String, ItemRelationKind, String, String)> {
    let mut out = structured.to_vec();
    for m in model {
        if !out.iter().any(|(t, _, _, _)| t == &m.item) {
            out.push((
                m.item.clone(),
                m.kind,
                m.why.clone(),
                m.source.clone().unwrap_or_else(|| "model".to_string()),
            ));
        }
    }
    out
}

/// Extracts deduplicated, verified `Blocks` targets so new items start blocked before launch.
pub(super) fn merge_blocking_deps(
    ws: &str,
    db: &crate::repo::Db,
    base_deps: &[String],
    extra_relations: &[(String, ItemRelationKind, String, String)],
) -> Vec<String> {
    let mut deps = base_deps.to_vec();
    for (target, kind, _, _) in extra_relations {
        if *kind == ItemRelationKind::Blocks
            && !deps.iter().any(|d| d == target)
            && db
                .item(target)
                .ok()
                .flatten()
                .is_some_and(|i| i.workspace_id == ws && i.kind == "task")
        {
            deps.push(target.clone());
        }
    }
    deps
}

/// Localized text for one placement rejection reason in inline thread error replies.
fn placement_rejection_text(reason: steve_types::PlacementRejection) -> String {
    use steve_types::PlacementRejection as R;
    match reason {
        R::NoCandidates => steve_i18n::t!("core.placement.no_candidates"),
        R::OutsideTeam => steve_i18n::t!("core.placement.outside_team"),
        R::Excluded => steve_i18n::t!("core.placement.excluded"),
        R::Bot => steve_i18n::t!("core.placement.bot"),
        R::Specialty => steve_i18n::t!("core.placement.specialty"),
        R::NoBindings => steve_i18n::t!("core.placement.no_bindings"),
        R::Unauthorized => steve_i18n::t!("core.placement.unauthorized"),
        R::Project => steve_i18n::t!("core.placement.project"),
        R::ProjectNodeUnbound => steve_i18n::t!("core.placement.project_node_unbound"),
        R::NodeMismatch => steve_i18n::t!("core.placement.node_mismatch"),
        R::Affinity => steve_i18n::t!("core.placement.affinity"),
        R::Tag => steve_i18n::t!("core.placement.tag"),
        R::Offline => steve_i18n::t!("core.placement.offline"),
        R::Harness => steve_i18n::t!("core.placement.harness"),
        R::SignIn => steve_i18n::t!("core.placement.signin"),
        R::SessionProbe => steve_i18n::t!("core.placement.session_probe"),
        R::Model => steve_i18n::t!("core.placement.model"),
        R::Effort => steve_i18n::t!("core.placement.effort"),
        R::Permission => steve_i18n::t!("core.placement.permission"),
        R::Pending => steve_i18n::t!("core.placement.pending"),
        R::Local => steve_i18n::t!("core.placement.local"),
        R::BindFailed => steve_i18n::t!("core.placement.bind_failed"),
        R::DispatchFailed => steve_i18n::t!("core.placement.dispatch_failed"),
        R::InvalidChoice => steve_i18n::t!("core.placement.invalid_choice"),
    }
}

/// Format a [`CoreError`] for user-visible inline thread replies instead of dumping raw enum codes.
fn format_thread_error(e: &CoreError) -> String {
    match e {
        CoreError::OfferPlacement {
            offer_title,
            blocked,
            ..
        } => {
            let reason = placement_rejection_text(blocked.reason);
            if offer_title.is_empty() {
                reason
            } else {
                steve_i18n::t!(
                    "core.thread.offer_blocked",
                    title = offer_title,
                    reason = reason
                )
            }
        }
        CoreError::Placement(blocked) => placement_rejection_text(blocked.reason),
        other => other.to_string(),
    }
}

/// Publishes `steve.thinking = false` when the task exits (even on early return or error).
struct ThinkingGuard<'a> {
    core: &'a Core,
    ws: &'a str,
    space: Option<&'a str>,
    mid: &'a str,
    task_id: &'a str,
    active: bool,
    is_main: bool,
}

impl Drop for ThinkingGuard<'_> {
    fn drop(&mut self) {
        if self.is_main {
            self.core.end_live_main(self.ws, self.task_id);
        }
        if self.active {
            self.core
                .store()
                .store()
                .publish(steve_types::LiveEvent::from(
                    steve_types::WorkLiveEvent::SteveThinking {
                        on: false,
                        ws: self.ws.to_owned().into(),
                        space: self.space.map(str::to_owned),
                        mid: Some(self.mid.to_owned().into()),
                        phase: None,
                        started_at: None,
                        at: Some(steve_types::Millis(now())),
                    },
                ));
        }
    }
}

/// Resolved route metadata carried into `commit_reply`.
pub(super) struct RouteInfo {
    pub kind: String,
    pub model_kind: String,
    pub guard: Option<String>,
    pub model: Option<String>,
    pub confidence: Option<f64>,
    pub signals: Vec<String>,
    pub ms: i64,
    pub project: Option<String>,
    pub tags: Vec<String>,
    pub offers: Vec<Offer>,
    pub step_json: Option<Value>,
}

impl Default for RouteInfo {
    fn default() -> Self {
        Self {
            kind: "answer".into(),
            model_kind: "answer".into(),
            guard: None,
            model: None,
            confidence: None,
            signals: vec![],
            ms: 0,
            project: None,
            tags: vec![],
            offers: vec![],
            step_json: None,
        }
    }
}

impl Core {
    pub(super) async fn execute_task(&self, task: &ThreadTask, lease: &str, stop: &Stop) {
        let ws = task.workspace_id.as_str();
        let space = task.space.as_str();
        let conv: Conv = match task.conv_json.as_deref() {
            Some(raw) => match serde_json::from_str::<Conv>(raw) {
                Ok(c) if c.space == space => c,
                _ => {
                    tracing::error!(task = %task.id, ws, space, "corrupt or mismatched task conv_json");
                    let mut meta = Map::new();
                    meta.insert("origin".into(), json!(task.origin_message_id));
                    meta.insert("rerun".into(), json!(task.origin_message_id));
                    meta.insert("error".into(), json!(true));
                    meta.insert(SYSTEM.into(), json!(true));
                    let _ = self.commit_simple(
                        task,
                        lease,
                        false,
                        "failed",
                        Some("（队列任务数据损坏，未自动执行，需要时请重试）"),
                        None,
                        Value::Object(meta),
                        &RouteInfo {
                            kind: "unknown".into(),
                            model_kind: "unknown".into(),
                            ..Default::default()
                        },
                        None,
                        None,
                        ReceiptDispatch::NoDispatch,
                        Some("corrupt_task"),
                        Some("corrupt or mismatched conv_json"),
                    );
                    return;
                }
            },
            None => {
                if space == super::MAIN {
                    Conv::main()
                } else {
                    Conv {
                        space: space.into(),
                        research: false,
                        items: false,
                        owner_only: false,
                        start: false,
                        hands_on: false,
                    }
                }
            }
        };
        let is_goal_tick = task.turn_cause == steve_types::TurnCause::GoalTick.as_str();
        let t0 = now();
        let is_main = !conv.guest() && space == super::MAIN && !is_goal_tick;
        let live_space = (!is_goal_tick && (conv.guest() || space != super::MAIN)).then_some(space);
        if is_main {
            self.begin_live_main(ws, &task.id, Some(&task.origin_message_id), t0);
        }
        if !is_goal_tick {
            self.store().store().publish(steve_types::LiveEvent::from(
                steve_types::WorkLiveEvent::SteveThinking {
                    on: true,
                    ws: ws.to_owned().into(),
                    space: live_space.map(str::to_owned),
                    mid: Some(task.origin_message_id.clone().into()),
                    phase: None,
                    started_at: Some(steve_types::Millis(t0)),
                    at: Some(steve_types::Millis(t0)),
                },
            ));
        }
        let _thinking = ThinkingGuard {
            core: self,
            ws,
            space: live_space,
            mid: &task.origin_message_id,
            task_id: &task.id,
            active: !is_goal_tick,
            is_main,
        };
        let steps = Mutex::new(Steps::default());
        if let Err(e) = self
            .execute_task_inner(task, lease, stop, &conv, &steps, t0)
            .await
        {
            tracing::error!(task = %task.id, ws, space, "thread task failed: {e}");
            let reply_text = (!is_goal_tick)
                .then(|| format!("（出错了：{}）", js_head(&format_thread_error(&e), 120)));
            let mut meta = Map::new();
            meta.insert("origin".into(), json!(task.origin_message_id));
            meta.insert("error".into(), json!(true));
            meta.insert(SYSTEM.into(), json!(true));
            meta.insert("steps".into(), lock(&steps).json(now() - t0));
            let _ = self.commit_simple(
                task,
                lease,
                false,
                "failed",
                reply_text.as_deref(),
                None,
                Value::Object(meta),
                &RouteInfo {
                    kind: if is_goal_tick { "goal_tick" } else { "unknown" }.into(),
                    model_kind: "unknown".into(),
                    ..Default::default()
                },
                None,
                None,
                ReceiptDispatch::NoDispatch,
                Some("task_error"),
                Some(&e.to_string()),
            );
        }
        // If `stop` / `stop_run` committed right before `set_task_token` or a non-stop
        // `commit_reply`, that commit returned `Fenced` while leaving this task `claimed` under
        // our lease with `cancel_requested_at != NULL`. Settle it cleanly as `stopped` so the
        // space head never stays stuck in `claimed`.
        let still_claimed_cancelled = self
            .store()
            .store()
            .read(|r| thread::task_by_id(r, &task.id))
            .ok()
            .flatten()
            .is_some_and(|cur| {
                cur.status == "claimed"
                    && cur.lease_token.as_deref() == Some(lease)
                    && cur.generation == task.generation
                    && cur.cancel_requested_at.is_some()
            });
        if still_claimed_cancelled {
            let _ = self.commit_stopped(task, lease, &steps, t0, &RouteInfo::default());
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn commit_simple(
        &self,
        task: &ThreadTask,
        lease: &str,
        allow_cancelled_stop: bool,
        outcome: &str,
        reply_text: Option<&str>,
        reply_item_id: Option<&str>,
        reply_meta: Value,
        route: &RouteInfo,
        route_outcome: Option<&str>,
        item_id: Option<&str>,
        dispatch: ReceiptDispatch<'_>,
        error_code: Option<&str>,
        error_detail: Option<&str>,
    ) -> Result<CommitOutcome> {
        let committed = self.store().store().write(|w| {
            thread::commit_reply(
                w,
                &CommitReplyInput {
                    task_id: &task.id,
                    lease_token: lease,
                    expected_generation: task.generation,
                    allow_cancelled_stop,
                    outcome,
                    reply_text,
                    existing_reply_id: None,
                    reply_item_id,
                    reply_meta: &reply_meta,
                    error_code,
                    route_kind: &route.kind,
                    model_kind: &route.model_kind,
                    route_guard: route.guard.as_deref(),
                    route_model: route.model.as_deref(),
                    route_confidence: route.confidence,
                    route_signals: &route.signals,
                    route_ms: route.ms,
                    route_outcome,
                    item_id,
                    dispatch,
                    delivery_ref_id: None,
                    model_call_id: None,
                    user_id: task.user_id.as_deref(),
                    project_id: route.project.as_deref().or(task.project_id.as_deref()),
                    answer_model: None,
                    harness: None,
                    harness_session: None,
                    tools: 0,
                    turns: 0,
                    first_text_ms: None,
                    error_detail,
                    record_attention_commit: task.space == super::MAIN
                        && task.user_id.is_some()
                        && task.turn_cause != steve_types::TurnCause::GoalTick.as_str(),
                },
            )
        })?;
        if let CommitOutcome::Committed {
            reply_message_id: Some(ref id),
            ..
        } = committed
        {
            if let ReceiptDispatch::Dispatched(disp_id) = dispatch {
                let _ = self.store().store().write(|w| {
                    thread::set_dispatch_reply_if_origin(w, disp_id, &task.origin_message_id, id)
                });
            }
            if let Some(item) = reply_item_id {
                super::flowback::adopt_quiet(self.store(), item, id);
            }
            self.said(&task.workspace_id, &task.space, id);
        }
        Ok(committed)
    }

    fn commit_stopped(
        &self,
        task: &ThreadTask,
        lease: &str,
        steps: &Mutex<Steps>,
        t0: i64,
        route: &RouteInfo,
    ) -> Result<()> {
        let mut meta = Map::new();
        meta.insert("origin".into(), json!(task.origin_message_id));
        meta.insert("stopped".into(), json!(true));
        meta.insert(SYSTEM.into(), json!(true));
        meta.insert("steps".into(), lock(steps).json(now() - t0));
        let reply_text = (task.turn_cause != steve_types::TurnCause::GoalTick.as_str())
            .then_some("好，停下了。要我换个方式就直接说。");
        self.commit_simple(
            task,
            lease,
            true,
            "stopped",
            reply_text,
            None,
            Value::Object(meta),
            route,
            None,
            None,
            ReceiptDispatch::NoDispatch,
            None,
            None,
        )?;
        Ok(())
    }

    fn commit_route_failed(
        &self,
        task: &ThreadTask,
        lease: &str,
        steps: &Mutex<Steps>,
        t0: i64,
        guest: bool,
        err: &crate::CoreError,
    ) -> Result<()> {
        let (error_code, reply_text, detail) = match err {
            crate::CoreError::Gateway(crate::gateway::GatewayError::LocalNodeUpdating)
            | crate::CoreError::Route(crate::gateway::RouteError::ModelCall(
                crate::gateway::GatewayError::LocalNodeUpdating,
            )) => {
                tracing::warn!(
                    run = %task.id,
                    ws = %task.workspace_id,
                    "thread router deferred: local node updating"
                );
                (
                    "local_node_updating",
                    steve_i18n::t!("core.node.local_updating"),
                    "local_node_updating".to_string(),
                )
            }
            crate::CoreError::Route(route_err) => {
                let detail = err.to_string();
                tracing::error!(
                    run = %task.id,
                    ws = %task.workspace_id,
                    "thread router failed: {detail}"
                );
                let (code, text) = crate::gateway::describe_route_error(route_err, guest);
                (code, text, detail)
            }
            crate::CoreError::Gateway(crate::gateway::GatewayError::HarnessUnavailable(u)) => {
                let detail = err.to_string();
                tracing::error!(
                    run = %task.id,
                    ws = %task.workspace_id,
                    "thread router failed: {detail}"
                );
                let (code, text) = if guest {
                    (
                        "route_failed",
                        steve_i18n::t!("core.thread.route_failed_guest"),
                    )
                } else {
                    crate::gateway::describe_harness_unavailable(u)
                };
                (code, text, detail)
            }
            _ => {
                let detail = err.to_string();
                tracing::error!(
                    run = %task.id,
                    ws = %task.workspace_id,
                    "thread router failed: {detail}"
                );
                (
                    "route_failed",
                    if guest {
                        steve_i18n::t!("core.thread.route_failed_guest")
                    } else {
                        steve_i18n::t!("core.thread.route_failed")
                    },
                    detail,
                )
            }
        };
        let mut meta = Map::new();
        meta.insert("origin".into(), json!(task.origin_message_id));
        meta.insert("error".into(), json!(true));
        meta.insert("error_code".into(), json!(error_code));
        meta.insert(SYSTEM.into(), json!(true));
        meta.insert("steps".into(), lock(steps).json(now() - t0));
        let route = RouteInfo::default();
        self.commit_simple(
            task,
            lease,
            false,
            "failed",
            Some(&reply_text),
            None,
            Value::Object(meta),
            &route,
            None,
            None,
            ReceiptDispatch::NoDispatch,
            Some(error_code),
            Some(&detail),
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_task_inner(
        &self,
        task: &ThreadTask,
        lease: &str,
        stop: &Stop,
        conv: &Conv,
        steps: &Mutex<Steps>,
        t0: i64,
    ) -> Result<()> {
        let db = self.store();
        let ws = task.workspace_id.as_str();
        let space = task.space.as_str();
        let mid = task.origin_message_id.as_str();
        let guest = conv.guest();
        let user = task.user_id.as_deref();

        if stop.is_stopped() || task.cancel_requested_at.is_some() {
            return self.commit_stopped(task, lease, steps, t0, &RouteInfo::default());
        }

        if task.turn_cause == steve_types::TurnCause::GoalTick.as_str() {
            return self.execute_goal_tick(task, lease, stop, t0).await;
        }

        let Some(om) = db.message(mid)? else {
            // Origin was deleted; settle cleanly with no reply.
            self.commit_simple(
                task,
                lease,
                true,
                "stopped",
                None,
                None,
                Value::Null,
                &RouteInfo::default(),
                None,
                None,
                ReceiptDispatch::NoDispatch,
                Some("origin_missing"),
                None,
            )?;
            return Ok(());
        };
        let text = om.text.as_str();
        let files: Vec<FileRef> = task
            .files_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| {
                om.meta
                    .get("files")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default()
            });
        let mentions: Vec<Mention> = task
            .mentions_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let refs: Vec<ThreadRef> = task
            .refs_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let to = SayTo {
            item: task.to_item.clone(),
            reply_to: task.to_reply_to.clone(),
            refs,
        };

        // 0. Forced inline revision (from suggest("here") or reroute(Inline)).
        if let Some(forced) = task.forced_kind.as_deref() {
            let route_json: Option<Value> = task
                .route_json
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok());
            let tags = route_json
                .as_ref()
                .and_then(|v| v.get("tags"))
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            let info = RouteInfo {
                kind: forced.into(),
                model_kind: forced.into(),
                guard: Some("forced".into()),
                project: task.project_id.clone(),
                tags,
                step_json: route_json,
                ..Default::default()
            };
            record_route_metric(ThreadRouteRefSource::None, ThreadRouteDelivery::Inline);
            return self
                .execute_inline(task, lease, stop, conv, text, &files, info, t0)
                .await;
        }

        // 1. Fixed rule: `/汇报` in MAIN (0 model calls).
        if !guest && text.trim() == "/汇报" {
            record_route_metric(ThreadRouteRefSource::None, ThreadRouteDelivery::Status);
            let i = Steps::begin(steps, "digest", json!({}));
            let mut d = Steps::end(steps, i, self.digest_text(ws), |_| json!({}))?;
            let notes = self
                .modules()
                .map(|m| m.registry.take_digest(ws))
                .unwrap_or_default();
            for n in notes {
                d.push_str(&format!("\n· {n}"));
            }
            let route = RouteInfo {
                kind: "status".into(),
                model_kind: "status".into(),
                guard: Some("fixed".into()),
                confidence: Some(1.0),
                ..Default::default()
            };
            let meta = json!({"origin": mid, "steps": lock(steps).json(now() - t0)});
            self.commit_simple(
                task,
                lease,
                false,
                "answered",
                Some(&d),
                None,
                meta,
                &route,
                None,
                None,
                ReceiptDispatch::NoDispatch,
                None,
                None,
            )?;
            return Ok(());
        }

        // 2. Explicit `@Bot` mention (Rule 1) -> dedicated fast title + deterministic project inference.
        //    Any attached structured `refs` become typed relations on the new item.
        let named = if !guest || conv.items {
            self.named_bot(ws, text)?
        } else {
            None
        };
        if let Some(bot) = named {
            let stripped = AT.replace(text, "").trim().to_string();
            let cleaned = if stripped.is_empty() {
                text.to_string()
            } else {
                stripped
            };
            let extra_rels = structured_relations(&to.refs, &[]);
            let ref_source = if to.refs.is_empty() {
                ThreadRouteRefSource::None
            } else {
                ThreadRouteRefSource::Structured
            };
            return self
                .prepare_and_execute_direct_item(
                    task,
                    lease,
                    stop,
                    conv,
                    text,
                    &cleaned,
                    &files,
                    user,
                    &mentions,
                    &extra_rels,
                    ref_source,
                    Some(bot),
                    "1",
                    "显式 @Bot 指定",
                    steps,
                    t0,
                )
                .await;
        }

        let confirm_offer_msg = self.open_offer_for_confirm(ws, mid, to.reply_to.as_deref())?;
        let active_offer_msg = self.active_open_offer(ws, mid, to.reply_to.as_deref())?;

        // 3. Deterministic structured delivery (`to.item`, bare `refs`, or open `to.reply_to`) in MAIN (0 router calls).
        if !guest {
            let skip_say_to_for_offer = to.item.is_none()
                && to.refs.is_empty()
                && to
                    .reply_to
                    .as_deref()
                    .is_some_and(|rid| active_offer_msg.as_ref().is_some_and(|m| m.id == rid));
            let quoted_open = if !skip_say_to_for_offer
                && to.item.is_none()
                && let Some(ref r_mid) = to.reply_to
                && let Some(item_id) = db.message(r_mid)?.and_then(|m| m.item_id)
                && db
                    .item(&item_id)?
                    .is_some_and(|i| i.workspace_id == ws && i.kind == "task" && !i.is_closed())
            {
                Some(item_id)
            } else {
                None
            };
            let bare_ref_targets: Vec<String> = to
                .refs
                .iter()
                .filter_map(|r| match r {
                    ThreadRef::Item {
                        id, relation: None, ..
                    } => Some(id.as_str().to_owned()),
                    _ => None,
                })
                .collect();

            let mut det_targets: Vec<String> = Vec::new();
            if let Some(ref explicit_item) = to.item {
                if db
                    .item(explicit_item)?
                    .is_some_and(|i| i.workspace_id == ws && i.kind == "task")
                {
                    det_targets.push(explicit_item.clone());
                }
            } else if let Some(q_item) = quoted_open {
                det_targets.push(q_item);
            }
            for id in bare_ref_targets {
                if !det_targets.contains(&id) {
                    det_targets.push(id);
                }
            }
            if !det_targets.is_empty() {
                let extra_rels = structured_relations(&to.refs, &det_targets);
                let mut info = RouteInfo {
                    kind: "supplement".into(),
                    model_kind: "supplement".into(),
                    guard: Some("structured".into()),
                    confidence: Some(1.0),
                    ..Default::default()
                };
                return self.deliver_item_refs(
                    task,
                    lease,
                    text,
                    &files,
                    user,
                    &det_targets,
                    &extra_rels,
                    ThreadRouteRefSource::Structured,
                    &mut info,
                    steps,
                    t0,
                );
            }
        }

        // 4. Open offer confirmation or project selection -> 0 router calls!
        //    Skip when structured refs are attached so typed relations are never dropped.
        if to.refs.is_empty()
            && let Some(offer_msg) = confirm_offer_msg.as_ref()
        {
            let open_offers = open_offers_of(&offer_msg.meta);
            if open_offers.len() == 1 && open_offers[0].project_needed {
                let open = &open_offers[0];
                let all_projects = db.projects(ws)?;
                if let Some(choice) = project_infer::match_project_reply(
                    text,
                    &open.project_candidates,
                    &all_projects,
                ) {
                    let action = OfferAction::TakeOne {
                        offer_id: Some(open.id.clone()),
                        overrides: OfferOverride {
                            project: Some(choice),
                            ..Default::default()
                        },
                    };
                    match self.offer_action_as_with_source(
                        ws,
                        &offer_msg.id,
                        action,
                        conv.start,
                        user,
                        OfferActionSource::Chat,
                    ) {
                        Ok(h) => {
                            return self.finish_offer_reply(
                                task,
                                lease,
                                &offer_msg.id,
                                h,
                                steps,
                                t0,
                            );
                        }
                        Err(
                            ref e @ (CoreError::OfferPlacement { .. }
                            | CoreError::Status(400 | 409, _)),
                        ) => {
                            let err_info = RouteInfo {
                                kind: "answer".into(),
                                model_kind: "answer".into(),
                                guard: Some("offer_project".into()),
                                confidence: Some(1.0),
                                ..Default::default()
                            };
                            return self.commit_offer_action_err(
                                task,
                                lease,
                                &offer_msg.id,
                                e,
                                &err_info,
                                steps,
                                t0,
                            );
                        }
                        Err(e) => return Err(e),
                    }
                } else if confirms(text) {
                    if open.project_candidates.len() == 1 {
                        let only = open.project_candidates[0].id.clone();
                        let action = OfferAction::TakeOne {
                            offer_id: Some(open.id.clone()),
                            overrides: OfferOverride {
                                project: Some(Some(only)),
                                ..Default::default()
                            },
                        };
                        match self.offer_action_as_with_source(
                            ws,
                            &offer_msg.id,
                            action,
                            conv.start,
                            user,
                            OfferActionSource::Chat,
                        ) {
                            Ok(h) => {
                                return self.finish_offer_reply(
                                    task,
                                    lease,
                                    &offer_msg.id,
                                    h,
                                    steps,
                                    t0,
                                );
                            }
                            Err(
                                ref e @ (CoreError::OfferPlacement { .. }
                                | CoreError::Status(400 | 409, _)),
                            ) => {
                                let err_info = RouteInfo {
                                    kind: "answer".into(),
                                    model_kind: "answer".into(),
                                    guard: Some("offer_project".into()),
                                    confidence: Some(1.0),
                                    ..Default::default()
                                };
                                return self.commit_offer_action_err(
                                    task,
                                    lease,
                                    &offer_msg.id,
                                    e,
                                    &err_info,
                                    steps,
                                    t0,
                                );
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    let names: Vec<&str> = open
                        .project_candidates
                        .iter()
                        .map(|c| c.name.as_str())
                        .collect();
                    let reminder = steve_i18n::t!(
                        "core.thread.offer_pick_project_remind",
                        projects = names.join(" / ")
                    );
                    let meta = json!({
                        "origin": mid,
                        "reply_to": offer_msg.id,
                        "offer_ref": offer_msg.id,
                        "steps": lock(steps).json(now() - t0),
                    });
                    record_route_metric(ThreadRouteRefSource::None, ThreadRouteDelivery::Ask);
                    self.commit_simple(
                        task,
                        lease,
                        false,
                        "answered",
                        Some(&reminder),
                        None,
                        meta,
                        &RouteInfo {
                            kind: "answer".into(),
                            model_kind: "answer".into(),
                            guard: Some("offer_project".into()),
                            confidence: Some(1.0),
                            ..Default::default()
                        },
                        Some("offer_pick_project"),
                        None,
                        ReceiptDispatch::NoDispatch,
                        None,
                        None,
                    )?;
                    return Ok(());
                }
            } else if confirms(text) {
                if open_offers.len() > 1 {
                    let first_group = open_offers
                        .first()
                        .and_then(|o| o.group.as_deref().map(|g| (o.round.as_deref(), g)));
                    let all_same_group = first_group.is_some_and(|(round, g)| {
                        !g.is_empty()
                            && open_offers.iter().all(|o| {
                                o.round.as_deref() == round && o.group.as_deref() == Some(g)
                            })
                    });
                    let (reply_text, meta) = if all_same_group {
                        let options: Vec<String> = open_offers
                            .iter()
                            .map(|o| {
                                if o.recommended {
                                    steve_i18n::t!(
                                        "core.thread.offer_option_recommended",
                                        title = o.title
                                    )
                                } else {
                                    o.title.clone()
                                }
                            })
                            .collect();
                        (
                            steve_i18n::t!("core.thread.offer_confirm_exclusive"),
                            json!({
                                "origin": mid,
                                "reply_to": offer_msg.id,
                                "offer_ref": offer_msg.id,
                                "ask": {"options": options},
                            }),
                        )
                    } else {
                        (
                            steve_i18n::t!(
                                "core.thread.offer_confirm_multiple",
                                count = open_offers.len()
                            ),
                            json!({"origin": mid, "reply_to": offer_msg.id, "offer_ref": offer_msg.id}),
                        )
                    };
                    let confirm_info = RouteInfo {
                        kind: "answer".into(),
                        model_kind: "answer".into(),
                        guard: Some("offer".into()),
                        confidence: Some(1.0),
                        ..Default::default()
                    };
                    record_route_metric(ThreadRouteRefSource::None, ThreadRouteDelivery::Ask);
                    self.commit_simple(
                        task,
                        lease,
                        false,
                        "answered",
                        Some(&reply_text),
                        None,
                        meta,
                        &confirm_info,
                        None,
                        None,
                        ReceiptDispatch::NoDispatch,
                        None,
                        None,
                    )?;
                    return Ok(());
                }
                let target_offer_id = open_offers.into_iter().next().map(|o| o.id);
                let h = self.offer_action_as_with_source(
                    ws,
                    &offer_msg.id,
                    OfferAction::TakeOne {
                        offer_id: target_offer_id,
                        overrides: OfferOverride::default(),
                    },
                    conv.start,
                    user,
                    OfferActionSource::Chat,
                )?;
                return self.finish_offer_reply(task, lease, &offer_msg.id, h, steps, t0);
            }
        }

        // 5. Tool-needing request preflight before any router or tool-less answer call (when
        //    research is off and hands_on + items is on, and no structured refs are present).
        if to.refs.is_empty()
            && !conv.research
            && conv.hands_on
            && conv.items
            && decide::needs_machine_tools(text)
        {
            record_route_metric(ThreadRouteRefSource::None, ThreadRouteDelivery::ItemSingle);
            return self.preflight_hands_on_item(
                task,
                lease,
                conv,
                text,
                &files,
                &RouteInfo {
                    kind: "answer".into(),
                    model_kind: "answer".into(),
                    guard: Some("preflight".into()),
                    confidence: Some(1.0),
                    ..Default::default()
                },
                steps,
                t0,
            );
        }

        // 6. Onboarding meeting or obvious short reply ("谢谢") -> 0 router calls!
        //    Messages carrying structured `refs` always route cleanly so typed relations never get swallowed.
        let history = self.history_before(ws, mid)?;
        let meeting = !guest
            && space == super::MAIN
            && to.refs.is_empty()
            && !decide::names_work(text)
            && super::research::asked_by_owner(db, user)
            && self.meeting(ws)?;

        let deterministic = if meeting {
            Some((
                Route::deterministic("research", text, None, "初次见面，没有问路由"),
                "meet",
            ))
        } else if to.refs.is_empty()
            && decide::obvious_reply(text, !files.is_empty())
            && active_offer_msg.is_none()
        {
            Some((
                Route::deterministic("answer", text, None, "简短寒暄或致谢，直接回复"),
                "obvious",
            ))
        } else {
            None
        };

        // 7. Ambiguous or plain-text-referenced message -> bounded router model call raced against stop.
        enum RouteAttempt {
            Routed(Result<std::result::Result<Route, crate::gateway::RouteAttemptError>>),
            Stopped,
        }
        let r0 = now();
        let (r, ms, det_guard) = match deterministic {
            Some((r, g)) => (r, now() - r0, Some(g)),
            None => {
                lock(&self.0.thread.running_phase)
                    .insert((ws.to_string(), space.to_string()), "route");
                self.phase_in(
                    ws,
                    (space != super::MAIN).then_some(space),
                    Some(&task.origin_message_id),
                    "route",
                );
                let routed = super::routed_text(text, &files);
                let active_offers = active_offer_msg
                    .as_ref()
                    .map(|m| ActiveOfferContext {
                        message_id: m.id.clone(),
                        offers: super::offer::open_offers_of(&m.meta),
                    })
                    .filter(|c| !c.offers.is_empty());
                let mut unusable_retries = 0u32;
                let mut needs_tools_retries = 0u32;
                let mut excluded_model: Option<String> = None;
                let mut no_tools_reminder = false;
                let r = loop {
                    let options = crate::gateway::RouteOptions {
                        exclude_model: excluded_model.as_deref(),
                        no_tools_reminder,
                    };
                    let attempt = tokio::select! {
                        res = self.route_in_with_context(
                            ws,
                            &routed,
                            &history,
                            false,
                            guest,
                            super::RouteTurnContext {
                                active_offers: active_offers.clone(),
                                refs: &to.refs,
                                options,
                            },
                        ) => RouteAttempt::Routed(res),
                        _ = stop.stopped() => RouteAttempt::Stopped,
                    };
                    if stop.is_stopped() {
                        lock(&self.0.thread.running_phase)
                            .remove(&(ws.to_string(), space.to_string()));
                        return self.commit_stopped(task, lease, steps, t0, &RouteInfo::default());
                    }
                    match attempt {
                        RouteAttempt::Stopped => {
                            lock(&self.0.thread.running_phase)
                                .remove(&(ws.to_string(), space.to_string()));
                            return self.commit_stopped(
                                task,
                                lease,
                                steps,
                                t0,
                                &RouteInfo::default(),
                            );
                        }
                        RouteAttempt::Routed(Ok(Ok(r))) => break r,
                        RouteAttempt::Routed(Ok(Err(ref attempt_err)))
                            if matches!(
                                attempt_err.error,
                                crate::gateway::RouteError::UnusableOutput(_)
                            ) && unusable_retries < ROUTE_UNUSABLE_OUTPUT_MAX_RETRIES =>
                        {
                            unusable_retries += 1;
                            tracing::warn!(
                                run = %task.id,
                                ws = %task.workspace_id,
                                attempt = unusable_retries,
                                "thread router returned unusable output ({}); retrying",
                                attempt_err.error
                            );
                            metrics::counter!(
                                "steve_router_retries_total",
                                "reason" => "unusable_output"
                            )
                            .increment(1);
                        }
                        RouteAttempt::Routed(Ok(Err(ref attempt_err)))
                            if matches!(
                                attempt_err.error,
                                crate::gateway::RouteError::ModelCall(
                                    crate::gateway::GatewayError::NeedsTools
                                )
                            ) && needs_tools_retries < ROUTE_NEEDS_TOOLS_MAX_RETRIES =>
                        {
                            needs_tools_retries += 1;
                            excluded_model =
                                (!attempt_err.model.is_empty()).then(|| attempt_err.model.clone());
                            no_tools_reminder = true;
                            tracing::warn!(
                                run = %task.id,
                                ws = %task.workspace_id,
                                attempt = needs_tools_retries,
                                harness = %attempt_err.harness,
                                model = %attempt_err.model,
                                exclude_model = ?excluded_model,
                                "thread router attempted tool use under tools_off; retrying once"
                            );
                            metrics::counter!(
                                "steve_router_retries_total",
                                "reason" => "needs_tools"
                            )
                            .increment(1);
                        }
                        RouteAttempt::Routed(Ok(Err(attempt_err))) => {
                            lock(&self.0.thread.running_phase)
                                .remove(&(ws.to_string(), space.to_string()));
                            let err: crate::CoreError = attempt_err.error.into();
                            return self.commit_route_failed(task, lease, steps, t0, guest, &err);
                        }
                        RouteAttempt::Routed(Err(e)) => {
                            lock(&self.0.thread.running_phase)
                                .remove(&(ws.to_string(), space.to_string()));
                            return self.commit_route_failed(task, lease, steps, t0, guest, &e);
                        }
                    }
                };
                lock(&self.0.thread.running_phase).remove(&(ws.to_string(), space.to_string()));
                (r, now() - r0, None)
            }
        };

        if stop.is_stopped() {
            return self.commit_stopped(task, lease, steps, t0, &RouteInfo::default());
        }
        if r.item_ref_rejected || r.relations_rejected > 0 {
            record_route_ref_rejected("model");
        }

        let mut d = decide::decide(&r, text, DecideCtx { named_bot: false });
        if guest {
            d = decide::for_guest(d, &r, conv.research, conv.items);
        }
        // Obvious greetings stay a single lightweight answer; owner-only chat questions and
        // owner `/a` turns whose router signals ask for a read-only lookup (`"lookup"` without
        // work signals) use research.
        if det_guard != Some("obvious") {
            let owner_research = conv.research
                && (conv.owner_only
                    || (conv.hands_on
                        && !decide::needs_machine_tools(text)
                        && decide::wants_lookup_research(&r)));
            d = decide::for_owner(d, owner_research);
        }
        let mut r = r;
        if let Some(g) = det_guard {
            d.guard = Some(g);
        }

        let model_ref_source = if !to.refs.is_empty() {
            ThreadRouteRefSource::Structured
        } else if r.item.is_some() || !r.items.is_empty() || !r.relations.is_empty() {
            ThreadRouteRefSource::Model
        } else {
            ThreadRouteRefSource::None
        };

        let mut step = route_step(&r, Some(&d), ms);
        let planned_delivery = match d.kind.as_str() {
            "answer" | "research" | "offer" => ThreadRouteDelivery::Inline,
            "config" => ThreadRouteDelivery::Config,
            "ask" => ThreadRouteDelivery::Ask,
            "supplement" => ThreadRouteDelivery::SupplementActive,
            "status" => ThreadRouteDelivery::Status,
            "reroute" => ThreadRouteDelivery::Reroute,
            _ if r.tasks.len() > 1 && (!guest || conv.items) => ThreadRouteDelivery::ItemMultiOffer,
            _ => ThreadRouteDelivery::ItemSingle,
        };
        let planned_split = if d.kind == "item" && r.tasks.len() > 1 && (!guest || conv.items) {
            r.tasks.len()
        } else if d.kind == "item" {
            1
        } else if d.kind == "supplement" {
            r.items.len().max(usize::from(r.item.is_some()))
        } else {
            0
        };
        stamp_route_step(&mut step, model_ref_source, planned_delivery, planned_split);
        lock(steps).route = Some(step.clone());
        let mut info = RouteInfo {
            kind: d.kind.clone(),
            model_kind: r.kind.clone(),
            guard: d.guard.map(String::from),
            model: r.model.clone(),
            confidence: Some(r.confidence),
            signals: r.signals.clone(),
            ms,
            project: r.project.clone(),
            tags: r.tag_ids.clone(),
            offers: d.offers.clone(),
            step_json: Some(step),
        };

        match d.kind.as_str() {
            "answer" | "research" => {
                record_route_metric(model_ref_source, ThreadRouteDelivery::Inline);
                self.execute_inline(task, lease, stop, conv, text, &files, info, t0)
                    .await
            }
            "config" => {
                record_route_metric(model_ref_source, ThreadRouteDelivery::Config);
                let request = with_earlier(text, &history);
                self.execute_config(task, lease, &request, user, &info, steps, t0)
                    .await
            }
            "ask" => {
                record_route_metric(model_ref_source, ThreadRouteDelivery::Ask);
                let q = if r.reply.trim().is_empty() {
                    "你指的是哪个？".to_string()
                } else {
                    r.reply.trim().to_string()
                };
                let mut meta = json!({
                    "origin": mid,
                    "ask": {"options": r.options},
                    "steps": lock(steps).json(now() - t0),
                });
                if let Some(ref om) = active_offer_msg
                    && let Some(obj) = meta.as_object_mut()
                {
                    obj.insert("offer_ref".into(), json!(om.id));
                }
                self.commit_simple(
                    task,
                    lease,
                    false,
                    "answered",
                    Some(&q),
                    None,
                    meta,
                    &info,
                    None,
                    None,
                    ReceiptDispatch::NoDispatch,
                    None,
                    None,
                )?;
                Ok(())
            }
            "supplement" => {
                let mut targets: Vec<String> = r.items.clone();
                if let Some(primary) = &r.item
                    && !targets.contains(primary)
                {
                    targets.insert(0, primary.clone());
                }
                if targets.is_empty() {
                    record_route_metric(ThreadRouteRefSource::None, ThreadRouteDelivery::Inline);
                    return self
                        .execute_inline(task, lease, stop, conv, text, &files, info, t0)
                        .await;
                }
                let structured_rels = structured_relations(&to.refs, &targets);
                let extra_rels = merge_item_relations(&structured_rels, &r.relations);
                let supp_ref_source = if !to.refs.is_empty() {
                    ThreadRouteRefSource::Structured
                } else {
                    ThreadRouteRefSource::Model
                };
                self.deliver_item_refs(
                    task,
                    lease,
                    text,
                    &files,
                    user,
                    &targets,
                    &extra_rels,
                    supp_ref_source,
                    &mut info,
                    steps,
                    t0,
                )
            }
            "status" => {
                record_route_metric(model_ref_source, ThreadRouteDelivery::Status);
                let id = r.item.clone().unwrap_or_default();
                let st = self.status_text(&id)?;
                let meta =
                    json!({"origin": mid, "status": id, "steps": lock(steps).json(now() - t0)});
                self.commit_simple(
                    task,
                    lease,
                    false,
                    "answered",
                    Some(&st),
                    None,
                    meta,
                    &info,
                    None,
                    Some(&id),
                    ReceiptDispatch::NoDispatch,
                    None,
                    None,
                )?;
                Ok(())
            }
            "offer" => {
                record_route_metric(model_ref_source, ThreadRouteDelivery::Inline);
                self.execute_offer_reply(
                    task,
                    lease,
                    conv,
                    user,
                    &r,
                    active_offer_msg.as_ref(),
                    &info,
                    steps,
                    t0,
                )
            }
            "reroute" => {
                record_route_metric(ThreadRouteRefSource::None, ThreadRouteDelivery::Reroute);
                self.execute_spoken_reroute(task, lease, text, &r, user, &info, steps, t0)
                    .await
            }
            _ => {
                let structured_rels = structured_relations(&to.refs, &[]);
                if r.tasks.len() > 1 && (!guest || conv.items) {
                    record_route_metric(model_ref_source, ThreadRouteDelivery::ItemMultiOffer);
                    record_route_split_tasks(r.tasks.len());
                    return self.execute_multi_item_offers(
                        task,
                        lease,
                        text,
                        &files,
                        &r,
                        &structured_rels,
                        &info,
                        steps,
                        t0,
                    );
                }
                let merged_rels = merge_item_relations(&structured_rels, &r.relations);
                if let Some(candidates) =
                    self.resolve_step8_project_or_offer(ws, text, &mut r, &mut info, steps)?
                {
                    let goal = format_item_goal(&r.goal, text);
                    let offer = Offer {
                        title: r.title.clone(),
                        goal,
                        relations: merged_rels
                            .iter()
                            .map(|(item, kind, why, source)| RouteRelation {
                                item: item.clone(),
                                kind: *kind,
                                why: why.clone(),
                                source: Some(source.clone()),
                            })
                            .collect(),
                        title_fallback: r.title_fallback,
                        ..Offer::default()
                    };
                    record_route_metric(model_ref_source, ThreadRouteDelivery::Inline);
                    return self.commit_project_offer(
                        task,
                        lease,
                        text,
                        &files,
                        &offer,
                        &r.tag_ids,
                        &candidates,
                        &info,
                        steps,
                        t0,
                    );
                }
                record_route_metric(model_ref_source, ThreadRouteDelivery::ItemSingle);
                record_route_split_tasks(1);
                self.execute_item(
                    task,
                    lease,
                    text,
                    &files,
                    user,
                    &mentions,
                    &r,
                    &merged_rels,
                    None,
                    conv.start,
                    &info,
                    steps,
                    t0,
                )
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn preflight_hands_on_item(
        &self,
        task: &ThreadTask,
        lease: &str,
        conv: &Conv,
        text: &str,
        files: &[FileRef],
        info: &RouteInfo,
        steps: &Mutex<Steps>,
        t0: i64,
    ) -> Result<()> {
        let ws = &task.workspace_id;
        let mid = &task.origin_message_id;
        let _one = lock(&self.0.thread.acting);
        match self.thread_item_intake(ThreadItem {
            ws,
            origin: mid,
            dispatch_slot: "",
            title: title::fallback_title(text),
            title_fallback: true,
            goal: text.to_string(),
            bot: None,
            node: None,
            node_tags: Vec::new(),
            placement_reason: None,
            placement_why: None,
            project: info.project.clone().map(Some),
            tags: vec![],
            deps: Vec::new(),
            files: files.to_vec(),
            from_question: decide::pure_question(text),
            answer: None,
            start: conv.start,
            by: task.user_id.clone(),
        }) {
            Ok(super::offer::ThreadItemOutcome::Item {
                item,
                already,
                dispatch_ref_id: disp_id,
            }) => {
                if already {
                    self.commit_simple(
                        task,
                        lease,
                        false,
                        "handed_off",
                        None,
                        None,
                        Value::Null,
                        info,
                        Some(handoff::NEEDS_TOOLS_OUTCOME),
                        Some(&item.id),
                        ReceiptDispatch::Dispatched(&disp_id),
                        None,
                        None,
                    )?;
                    return Ok(());
                }
                metrics::counter!("steve_gateway_handoffs_total").increment(1);
                let reply_text = self.unplaced_reply(&item).unwrap_or_else(|| {
                    handoff::handed_off(
                        &item.id,
                        &self.bot_name(&item),
                        item.phase == crate::cycle::READY,
                    )
                });
                let meta = json!({
                    "origin": mid,
                    "steps": lock(steps).json(now() - t0),
                    "handoff": {"why": handoff::NEEDS_TOOLS_OUTCOME, "item": item.id},
                });
                self.commit_simple(
                    task,
                    lease,
                    false,
                    "handed_off",
                    Some(&reply_text),
                    Some(&item.id),
                    meta,
                    info,
                    Some(handoff::NEEDS_TOOLS_OUTCOME),
                    Some(&item.id),
                    ReceiptDispatch::Dispatched(&disp_id),
                    None,
                    None,
                )?;
                Ok(())
            }
            Ok(super::offer::ThreadItemOutcome::Deferred(outcome)) => {
                let (route_outcome, reply_text, decision_id) = match outcome {
                    steve_types::IntakeOutcome::Proposed { decision_id }
                    | steve_types::IntakeOutcome::Folded { decision_id } => (
                        "proposed",
                        Some("这件事我先记下，待主人确认后再建事项。"),
                        Some(decision_id),
                    ),
                    steve_types::IntakeOutcome::Muted
                    | steve_types::IntakeOutcome::RateLimited
                    | steve_types::IntakeOutcome::Created { .. } => ("recorded", None, None),
                };
                let meta = json!({
                    "origin": mid,
                    "decision_id": decision_id,
                    "steps": lock(steps).json(now() - t0),
                });
                self.commit_simple(
                    task,
                    lease,
                    false,
                    "answered",
                    reply_text,
                    None,
                    meta,
                    info,
                    Some(route_outcome),
                    None,
                    ReceiptDispatch::NoDispatch,
                    None,
                    None,
                )?;
                Ok(())
            }
            Err(e) => {
                tracing::warn!(origin = mid, "preflight hand-off failed: {e}");
                let reply_text = handoff::not_handed_off(&e.to_string());
                let meta = json!({
                    "origin": mid,
                    "error": true,
                    SYSTEM: true,
                    "steps": lock(steps).json(now() - t0),
                });
                self.commit_simple(
                    task,
                    lease,
                    false,
                    "failed",
                    Some(&reply_text),
                    None,
                    meta,
                    info,
                    None,
                    None,
                    ReceiptDispatch::NoDispatch,
                    Some("handoff_failed"),
                    Some(&e.to_string()),
                )?;
                Ok(())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_config(
        &self,
        task: &ThreadTask,
        lease: &str,
        text: &str,
        user: Option<&str>,
        info: &RouteInfo,
        steps: &Mutex<Steps>,
        t0: i64,
    ) -> Result<()> {
        let ws = &task.workspace_id;
        self.phase_in(
            ws,
            (task.space != super::MAIN).then_some(task.space.as_str()),
            Some(&task.origin_message_id),
            "config",
        );
        let i = Steps::begin(
            steps,
            "draft_config",
            json!({"request": js_head(text, 200)}),
        );
        let res = self.config_request(ws, text, user).await;
        let (ask, ds) = Steps::end(steps, i, res, |(_, ds)| {
            json!({
                "targets": ds.iter().map(|d| d.title.clone()).collect::<Vec<_>>(),
                "changes": ds
                    .iter()
                    .filter_map(|d| d.proposal.as_ref())
                    .map(|p| p["changes"].as_array().map_or(0, Vec::len))
                    .sum::<usize>(),
            })
        })?;
        let outcome = if ask {
            crate::changes::ConfigAutoApplyOutcome::default()
        } else {
            self.config_auto_apply(ws, user, &ds).await
        };
        let (reply_text, extra_meta) = config_reply(ask, &ds, &outcome);
        let mut meta = match extra_meta {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        };
        meta.insert("origin".into(), json!(task.origin_message_id));
        meta.insert("steps".into(), lock(steps).json(now() - t0));
        self.commit_simple(
            task,
            lease,
            false,
            "answered",
            Some(&reply_text),
            None,
            Value::Object(meta),
            info,
            None,
            None,
            ReceiptDispatch::NoDispatch,
            None,
            None,
        )?;
        Ok(())
    }

    fn status_text(&self, id: &str) -> Result<String> {
        let Some(i) = self.store().item(id)? else {
            return Ok(format!("没找到 {id}。"));
        };
        let mut s = format!(
            "{}「{}」：{}。",
            i.id,
            i.title,
            i.outcome.as_deref().unwrap_or_else(|| i.phase.as_str())
        );
        if !i.plan.is_empty() {
            let done = i.plan.iter().filter(|p| p.done).count();
            s.push_str(&format!("计划完成 {done}/{} 步。", i.plan.len()));
        }
        if let Some(d) = self
            .store()
            .decisions_of_item(id)?
            .into_iter()
            .rfind(|d| d.kind == "accept" && d.status == steve_types::DecisionStatus::Open)
        {
            let first = d.draft.split("\n\n").next().unwrap_or("");
            s.push_str(&format!("\n\n已经交付，等你验收：{}", js_head(first, 600)));
        }
        Ok(s)
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_spoken_reroute(
        &self,
        task: &ThreadTask,
        lease: &str,
        text: &str,
        r: &Route,
        user: Option<&str>,
        info: &RouteInfo,
        steps: &Mutex<Steps>,
        t0: i64,
    ) -> Result<()> {
        let ws = &task.workspace_id;
        let mid = &task.origin_message_id;
        let msgs = self.store().messages(ws)?;
        if TO_INLINE.is_match(text) {
            let dispatches = self
                .store()
                .store()
                .read(|rd| thread::dispatches_of_workspace(rd, ws))?;
            let target = dispatches.into_iter().find(|t| {
                let Some(ref iid) = t.target_item_id else {
                    return false;
                };
                r.item.as_deref().is_none_or(|i| i == iid)
                    && now() - t.created <= REROUTE_WINDOW
                    && self
                        .store()
                        .item(iid)
                        .ok()
                        .flatten()
                        .is_some_and(|i| !i.is_closed())
            });
            if let Some(t) = target
                && let Some(item_id) = t.target_item_id.clone()
                && let Some(rm) = t.reply_message_id.clone()
            {
                let h = self
                    .reroute(ws, &rm, super::RerouteTo::Inline, user)
                    .await?;
                let meta = json!({
                    "origin": mid,
                    "reply_to": h.message_id,
                    "steps": lock(steps).json(now() - t0),
                });
                let reply_text = format!("好，{item_id} 不做了，改在这里回答。");
                self.commit_simple(
                    task,
                    lease,
                    false,
                    "answered",
                    Some(&reply_text),
                    None,
                    meta,
                    info,
                    None,
                    Some(&item_id),
                    ReceiptDispatch::NoDispatch,
                    None,
                    None,
                )?;
                return Ok(());
            }
        } else {
            let target = msgs
                .iter()
                .rev()
                .filter(|m| m.id != *mid)
                .take(10)
                .find(|m| {
                    m.author == "steve" && m.meta.get("chat").is_some_and(crate::gateway::truthy)
                });
            if let Some(m) = target.cloned() {
                let h = self
                    .reroute(ws, &m.id, super::RerouteTo::Item, user)
                    .await?;
                let item = h.item.map(|i| i.id);
                let reply_text = item.as_ref().map(|i| format!("好，已经做成 {i}。"));
                let (outcome, dispatch) = match h.dispatch_ref_id.as_deref() {
                    Some(id) => ("handed_off", ReceiptDispatch::Dispatched(id)),
                    None => ("answered", ReceiptDispatch::NoDispatch),
                };
                let meta = json!({"origin": mid, "steps": lock(steps).json(now() - t0)});
                self.commit_simple(
                    task,
                    lease,
                    false,
                    outcome,
                    reply_text.as_deref(),
                    item.as_deref(),
                    meta,
                    info,
                    None,
                    item.as_deref(),
                    dispatch,
                    None,
                    None,
                )?;
                return Ok(());
            }
        }
        let meta = json!({"origin": mid, "steps": lock(steps).json(now() - t0)});
        self.commit_simple(
            task,
            lease,
            false,
            "answered",
            Some("是哪一条？我没找到最近能改的那条。"),
            None,
            meta,
            info,
            None,
            None,
            ReceiptDispatch::NoDispatch,
            None,
            None,
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_multi_item_offers(
        &self,
        task: &ThreadTask,
        lease: &str,
        _text: &str,
        files: &[FileRef],
        r: &Route,
        structured_rels: &[(String, ItemRelationKind, String, String)],
        info: &RouteInfo,
        steps: &Mutex<Steps>,
        t0: i64,
    ) -> Result<()> {
        let ws = &task.workspace_id;
        let mid = &task.origin_message_id;
        let db = self.store();
        let mut made = vec![];
        for t in &r.new_tags {
            made.push(db.tag_create(ws, &t.name, &t.cat, &t.description, "Steve")?);
        }
        let mut tag_ids: Vec<String> = vec![];
        for id in r.tag_ids.iter().chain(made.iter().map(|t| &t.id)) {
            if !tag_ids.contains(id) {
                tag_ids.push(id.clone());
            }
        }
        let mut tasks = r.tasks.clone();
        for o in &mut tasks {
            for (target, kind, why, src) in structured_rels {
                if !o.relations.iter().any(|existing| &existing.item == target) {
                    o.relations.push(RouteRelation {
                        item: target.clone(),
                        kind: *kind,
                        why: why.clone(),
                        source: Some(src.clone()),
                    });
                }
            }
        }
        let offers = self.offers_meta(ws, &tasks, r.project.as_deref(), &tag_ids)?;
        let count = tasks.len();
        let reply_text = if !r.reply.trim().is_empty() {
            r.reply.trim().to_string()
        } else {
            steve_i18n::t!("core.thread.multi_task_offers", count = count)
        };
        let mut meta_map = Map::new();
        meta_map.insert("origin".into(), json!(mid));
        meta_map.insert("offers".into(), json!(offers));
        if !files.is_empty() {
            meta_map.insert("chatFiles".into(), json!(files));
        }
        meta_map.insert("steps".into(), lock(steps).json(now() - t0));
        let meta = Value::Object(meta_map);
        let committed = self.commit_simple(
            task,
            lease,
            false,
            "answered",
            Some(&reply_text),
            None,
            meta,
            info,
            Some("offer"),
            None,
            ReceiptDispatch::NoDispatch,
            None,
            None,
        )?;
        if let CommitOutcome::Committed {
            reply_message_id: Some(ref reply_id),
            ..
        } = committed
        {
            let _ = self.fold_offers(ws, reply_id);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_item(
        &self,
        task: &ThreadTask,
        lease: &str,
        text: &str,
        files: &[FileRef],
        user: Option<&str>,
        mentions: &[Mention],
        r: &Route,
        extra_relations: &[(String, ItemRelationKind, String, String)],
        named: Option<crate::repo::Bot>,
        start: bool,
        info: &RouteInfo,
        steps: &Mutex<Steps>,
        t0: i64,
    ) -> Result<()> {
        let db = self.store();
        let ws = &task.workspace_id;
        let mid = &task.origin_message_id;
        if let (Some(b), Some(rs)) = (&named, lock(steps).route.as_mut()) {
            rs["picked"] = json!(b.id);
        }
        let goal = if named.is_some() {
            AT.replace(text, "").to_string()
        } else {
            format_item_goal(&r.goal, text)
        };
        let mut made = vec![];
        for t in &r.new_tags {
            made.push(db.tag_create(ws, &t.name, &t.cat, &t.description, "Steve")?);
        }
        let mut tag_ids: Vec<String> = vec![];
        for id in r.tag_ids.iter().chain(made.iter().map(|t| &t.id)) {
            if !tag_ids.contains(id) {
                tag_ids.push(id.clone());
            }
        }
        let bot = named.as_ref().map(|b| b.id.clone());
        self.phase_in(
            ws,
            (task.space != super::MAIN).then_some(task.space.as_str()),
            Some(mid),
            "item",
        );
        let i = Steps::begin(
            steps,
            "create_item",
            json!({"title": r.title, "bot": bot, "project": r.project, "tags": tag_ids, "files": files.len()}),
        );
        let initial_deps = merge_blocking_deps(ws, db, &[], extra_relations);
        let _one = lock(&self.0.thread.acting);
        let res = self.thread_item_intake(ThreadItem {
            ws,
            origin: mid,
            dispatch_slot: "",
            title: r.title.clone(),
            title_fallback: r.title_fallback,
            goal,
            bot,
            node: None,
            node_tags: Vec::new(),
            placement_reason: None,
            placement_why: None,
            project: if r.explicit_no_project {
                Some(None)
            } else {
                r.project.clone().map(Some)
            },
            tags: tag_ids.clone(),
            deps: initial_deps,
            files: files.to_vec(),
            from_question: r.signals.iter().any(|s| s == "question"),
            answer: None,
            start,
            by: user.map(String::from),
        });
        let (item, already, disp_id) = match Steps::end(steps, i, res, |out| match out {
            super::offer::ThreadItemOutcome::Item { item, .. } => {
                json!({"item": item.id, "bot": item.bot_id, "project": item.project_id})
            }
            super::offer::ThreadItemOutcome::Deferred(o) => {
                json!({"outcome": o.as_str()})
            }
        })? {
            super::offer::ThreadItemOutcome::Item {
                item,
                already,
                dispatch_ref_id,
            } => (item, already, dispatch_ref_id),
            super::offer::ThreadItemOutcome::Deferred(outcome) => {
                let (route_outcome, reply_text, decision_id) = match outcome {
                    steve_types::IntakeOutcome::Proposed { decision_id }
                    | steve_types::IntakeOutcome::Folded { decision_id } => (
                        "proposed",
                        Some("这件事我先记下，待主人确认后再建事项。"),
                        Some(decision_id),
                    ),
                    steve_types::IntakeOutcome::Muted
                    | steve_types::IntakeOutcome::RateLimited
                    | steve_types::IntakeOutcome::Created { .. } => ("recorded", None, None),
                };
                let meta = json!({
                    "origin": mid,
                    "decision_id": decision_id,
                    "steps": lock(steps).json(now() - t0),
                });
                self.commit_simple(
                    task,
                    lease,
                    false,
                    "answered",
                    reply_text,
                    None,
                    meta,
                    info,
                    Some(route_outcome),
                    None,
                    ReceiptDispatch::NoDispatch,
                    None,
                    None,
                )?;
                return Ok(());
            }
        };
        if already {
            self.commit_simple(
                task,
                lease,
                false,
                "handed_off",
                None,
                None,
                Value::Null,
                info,
                None,
                Some(&item.id),
                ReceiptDispatch::Dispatched(&disp_id),
                None,
                None,
            )?;
            return Ok(());
        }
        if !extra_relations.is_empty() {
            self.apply_item_relations(ws, &item.id, extra_relations, user.unwrap_or("me"));
        }
        let tag_ids = db.tags_of_item(&item.id)?;
        let tag_text = if tag_ids.is_empty() {
            String::new()
        } else {
            let mut names = vec![];
            for id in &tag_ids {
                let name = db.tag(id)?.map(|t| t.name).unwrap_or_default();
                names.push(format!(
                    "{name}{}",
                    if made.iter().any(|m| &m.id == id) {
                        "（新建）"
                    } else {
                        ""
                    }
                ));
            }
            format!(" 标签：{}。", names.join("、"))
        };
        let head = self.unplaced_reply(&item).unwrap_or_else(|| match &named {
            Some(b) => format!("按你指定的，交给 {} Bot 了。", b.name),
            None => format!("好，交给 {} 了，做完请你验收。", self.bot_name(&item)),
        });
        let people = match self.item_people(ws, user, &item.id, text, mentions) {
            Some(n) => format!(" {n}。"),
            None => String::new(),
        };
        let reply_text = format!("{head}{tag_text}{people}");
        let meta = json!({"origin": mid, "steps": lock(steps).json(now() - t0)});
        self.commit_simple(
            task,
            lease,
            false,
            "handed_off",
            Some(&reply_text),
            Some(&item.id),
            meta,
            info,
            None,
            Some(&item.id),
            ReceiptDispatch::Dispatched(&disp_id),
            None,
            None,
        )?;
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    fn commit_offer_already_closed(
        &self,
        task: &ThreadTask,
        lease: &str,
        offer_msg_id: &str,
        info: &RouteInfo,
        steps: &Mutex<Steps>,
        t0: i64,
    ) -> Result<()> {
        let closed_text = steve_i18n::t!("core.thread.offer_already_closed");
        let meta = json!({
            "origin": task.origin_message_id,
            "reply_to": offer_msg_id,
            "steps": lock(steps).json(now() - t0),
        });
        self.commit_simple(
            task,
            lease,
            false,
            "answered",
            Some(&closed_text),
            None,
            meta,
            info,
            None,
            None,
            ReceiptDispatch::NoDispatch,
            None,
            None,
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_offer_action_err(
        &self,
        task: &ThreadTask,
        lease: &str,
        offer_msg_id: &str,
        err: &CoreError,
        info: &RouteInfo,
        steps: &Mutex<Steps>,
        t0: i64,
    ) -> Result<()> {
        let text = match err {
            CoreError::Status(_, msg) => msg.clone(),
            other => format_thread_error(other),
        };
        let meta = json!({
            "origin": task.origin_message_id,
            "reply_to": offer_msg_id,
            "offer_ref": offer_msg_id,
            "steps": lock(steps).json(now() - t0),
        });
        self.commit_simple(
            task,
            lease,
            false,
            "answered",
            Some(&text),
            None,
            meta,
            info,
            None,
            None,
            ReceiptDispatch::NoDispatch,
            None,
            None,
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_offer_reply(
        &self,
        task: &ThreadTask,
        lease: &str,
        conv: &Conv,
        user: Option<&str>,
        r: &Route,
        offer_msg: Option<&crate::repo::Message>,
        info: &RouteInfo,
        steps: &Mutex<Steps>,
        t0: i64,
    ) -> Result<()> {
        let ws = &task.workspace_id;
        let mid = &task.origin_message_id;
        let reply_hint = || {
            let trimmed = r.reply.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        };
        let (Some(offer_msg), Some(offer_reply)) = (offer_msg, r.offer_reply.as_ref()) else {
            let fallback = reply_hint().unwrap_or_else(|| steve_i18n::t!("core.message.no_offer"));
            let meta = json!({"origin": mid, "steps": lock(steps).json(now() - t0)});
            self.commit_simple(
                task,
                lease,
                false,
                "answered",
                Some(&fallback),
                None,
                meta,
                info,
                None,
                None,
                ReceiptDispatch::NoDispatch,
                None,
                None,
            )?;
            return Ok(());
        };
        match offer_reply {
            OfferReply::Dismiss { offer_ids } => {
                match self.offer_action_as_with_source(
                    ws,
                    &offer_msg.id,
                    OfferAction::Dismiss {
                        offer_ids: offer_ids.clone(),
                    },
                    conv.start,
                    user,
                    OfferActionSource::Chat,
                ) {
                    Ok(_) => {
                        let text = reply_hint()
                            .unwrap_or_else(|| steve_i18n::t!("core.thread.offer_dismissed_reply"));
                        let meta = json!({
                            "origin": mid,
                            "reply_to": offer_msg.id,
                            "steps": lock(steps).json(now() - t0),
                        });
                        self.commit_simple(
                            task,
                            lease,
                            false,
                            "answered",
                            Some(&text),
                            None,
                            meta,
                            info,
                            Some("offer_dismissed"),
                            None,
                            ReceiptDispatch::NoDispatch,
                            None,
                            None,
                        )?;
                    }
                    Err(
                        ref
                        e @ (CoreError::OfferPlacement { .. } | CoreError::Status(400 | 409, _)),
                    ) => {
                        self.commit_offer_action_err(
                            task,
                            lease,
                            &offer_msg.id,
                            e,
                            info,
                            steps,
                            t0,
                        )?;
                    }
                    Err(e) => return Err(e),
                }
                Ok(())
            }
            OfferReply::Take { offer_ids } => {
                let project_override: Option<Option<String>> = if r.explicit_no_project {
                    Some(None)
                } else {
                    r.project.clone().map(Some)
                };
                let make_override = || OfferOverride {
                    project: project_override.clone(),
                    ..Default::default()
                };
                let action = match offer_ids.as_slice() {
                    [] => OfferAction::TakeOne {
                        offer_id: None,
                        overrides: make_override(),
                    },
                    [id] => OfferAction::TakeOne {
                        offer_id: Some(id.clone()),
                        overrides: make_override(),
                    },
                    ids => OfferAction::TakeAll {
                        items: ids
                            .iter()
                            .map(|id| OfferBatchItem {
                                offer_id: id.clone(),
                                overrides: make_override(),
                            })
                            .collect(),
                    },
                };
                match self.offer_action_as_with_source(
                    ws,
                    &offer_msg.id,
                    action,
                    conv.start,
                    user,
                    OfferActionSource::Chat,
                ) {
                    Ok(h) => {
                        if h.already && h.item.is_none() && h.items.is_empty() {
                            return self.commit_offer_already_closed(
                                task,
                                lease,
                                &offer_msg.id,
                                info,
                                steps,
                                t0,
                            );
                        }
                        let (outcome, dispatch) = match h.dispatch_ref_id.as_deref() {
                            Some(id) => ("handed_off", ReceiptDispatch::Dispatched(id)),
                            None => ("answered", ReceiptDispatch::NoDispatch),
                        };
                        let _ = self.store().store().write(|w| {
                            thread::commit_reply(
                                w,
                                &CommitReplyInput {
                                    task_id: &task.id,
                                    lease_token: lease,
                                    expected_generation: task.generation,
                                    allow_cancelled_stop: false,
                                    outcome,
                                    reply_text: None,
                                    existing_reply_id: (!h.message_id.is_empty())
                                        .then_some(h.message_id.as_str()),
                                    reply_item_id: None,
                                    reply_meta: &Value::Null,
                                    error_code: None,
                                    route_kind: &info.kind,
                                    model_kind: &info.model_kind,
                                    route_guard: info.guard.as_deref(),
                                    route_model: info.model.as_deref(),
                                    route_confidence: info.confidence,
                                    route_signals: &info.signals,
                                    route_ms: info.ms,
                                    route_outcome: Some("offer_taken"),
                                    item_id: h.item.as_ref().map(|i| i.id.as_str()),
                                    dispatch,
                                    delivery_ref_id: None,
                                    model_call_id: None,
                                    user_id: task.user_id.as_deref(),
                                    project_id: task.project_id.as_deref(),
                                    answer_model: None,
                                    harness: None,
                                    harness_session: None,
                                    tools: 0,
                                    turns: 0,
                                    first_text_ms: None,
                                    error_detail: None,
                                    record_attention_commit: false,
                                },
                            )
                        })?;
                    }
                    Err(
                        ref
                        e @ (CoreError::OfferPlacement { .. } | CoreError::Status(400 | 409, _)),
                    ) => {
                        self.commit_offer_action_err(
                            task,
                            lease,
                            &offer_msg.id,
                            e,
                            info,
                            steps,
                            t0,
                        )?;
                    }
                    Err(e) => return Err(e),
                }
                Ok(())
            }
        }
    }

    fn finish_offer_reply(
        &self,
        task: &ThreadTask,
        lease: &str,
        offer_msg_id: &str,
        h: super::Handled,
        steps: &Mutex<Steps>,
        t0: i64,
    ) -> Result<()> {
        if h.already && h.item.is_none() && h.items.is_empty() {
            let confirm_info = RouteInfo {
                kind: "answer".into(),
                model_kind: "answer".into(),
                guard: Some("offer".into()),
                confidence: Some(1.0),
                ..Default::default()
            };
            record_route_metric(ThreadRouteRefSource::None, ThreadRouteDelivery::Inline);
            return self.commit_offer_already_closed(
                task,
                lease,
                offer_msg_id,
                &confirm_info,
                steps,
                t0,
            );
        }
        record_route_metric(ThreadRouteRefSource::None, ThreadRouteDelivery::ItemSingle);
        let (outcome, dispatch) = match h.dispatch_ref_id.as_deref() {
            Some(id) => ("handed_off", ReceiptDispatch::Dispatched(id)),
            None => ("answered", ReceiptDispatch::NoDispatch),
        };
        let _ = self.store().store().write(|w| {
            thread::commit_reply(
                w,
                &CommitReplyInput {
                    task_id: &task.id,
                    lease_token: lease,
                    expected_generation: task.generation,
                    allow_cancelled_stop: false,
                    outcome,
                    reply_text: None,
                    existing_reply_id: (!h.message_id.is_empty()).then_some(h.message_id.as_str()),
                    reply_item_id: None,
                    reply_meta: &Value::Null,
                    error_code: None,
                    route_kind: "item",
                    model_kind: "item",
                    route_guard: Some("offer"),
                    route_model: None,
                    route_confidence: Some(1.0),
                    route_signals: &[],
                    route_ms: 0,
                    route_outcome: Some("offer_taken"),
                    item_id: h.item.as_ref().map(|i| i.id.as_str()),
                    dispatch,
                    delivery_ref_id: None,
                    model_call_id: None,
                    user_id: task.user_id.as_deref(),
                    project_id: task.project_id.as_deref(),
                    answer_model: None,
                    harness: None,
                    harness_session: None,
                    tools: 0,
                    turns: 0,
                    first_text_ms: None,
                    error_detail: None,
                    record_attention_commit: false,
                },
            )
        })?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn prepare_and_execute_direct_item(
        &self,
        task: &ThreadTask,
        lease: &str,
        stop: &Stop,
        conv: &Conv,
        text: &str,
        cleaned: &str,
        files: &[FileRef],
        user: Option<&str>,
        mentions: &[Mention],
        extra_relations: &[(String, ItemRelationKind, String, String)],
        ref_source: ThreadRouteRefSource,
        explicit_bot: Option<crate::repo::Bot>,
        guard: &'static str,
        why: &'static str,
        steps: &Mutex<Steps>,
        t0: i64,
    ) -> Result<()> {
        let ws = &task.workspace_id;
        let space = task.space.as_str();
        let r0 = now();
        let goal = if explicit_bot.is_some() {
            cleaned.to_string()
        } else {
            text.to_string()
        };
        let inferred = self.infer_project(ws, &goal)?;
        let ctx = self.route_ctx_in(ws, conv.guest())?;

        lock(&self.0.thread.running_phase).insert((ws.to_string(), space.to_string()), "route");
        self.phase_in(
            ws,
            (space != super::MAIN).then_some(space),
            Some(&task.origin_message_id),
            "route",
        );
        let gw_fut = crate::stats::tagged(
            "title",
            ws,
            crate::gateway::name_item(self.gw(), &ctx, &goal),
        );
        let named = tokio::select! {
            biased;
            _ = stop.token.cancelled() => {
                lock(&self.0.thread.running_phase).remove(&(ws.to_string(), space.to_string()));
                metrics::counter!("steve_thread_title_generations_total", "outcome" => "fallback_cancelled").increment(1);
                return self.commit_stopped(task, lease, steps, t0, &RouteInfo::default());
            }
            res = gw_fut => {
                lock(&self.0.thread.running_phase).remove(&(ws.to_string(), space.to_string()));
                match res {
                    Ok(Some(n)) => {
                        metrics::counter!("steve_thread_title_generations_total", "outcome" => "generated").increment(1);
                        Some(n)
                    }
                    Ok(None) => {
                        metrics::counter!("steve_thread_title_generations_total", "outcome" => "fallback_invalid").increment(1);
                        None
                    }
                    Err(e) => {
                        metrics::counter!("steve_thread_title_generations_total", "outcome" => "fallback_error").increment(1);
                        tracing::warn!(ws, "name_item failed; using deterministic fallback title: {e}");
                        None
                    }
                }
            }
        };
        if stop.is_stopped() {
            return self.commit_stopped(task, lease, steps, t0, &RouteInfo::default());
        }

        let (
            title,
            title_fallback,
            tag_ids,
            model_project,
            model_project_needed,
            model_explicit_no_project,
        ) = match named {
            Some(n) => (
                n.title,
                false,
                n.tag_ids,
                n.project,
                n.project_needed,
                n.explicit_no_project,
            ),
            None => (
                title::fallback_title(cleaned),
                true,
                vec![],
                None,
                false,
                false,
            ),
        };

        let mut resolved_project: Option<String> = None;
        let mut explicit_no_project = false;
        let mut ask_candidates: Option<Vec<ProjectCandidate>> = None;
        if model_explicit_no_project {
            resolved_project = None;
            explicit_no_project = true;
        } else {
            match inferred {
                ProjectMatch::Matched { project_id, .. } => {
                    resolved_project = Some(project_id);
                }
                ProjectMatch::Ambiguous { candidates, .. } => {
                    if let Some(pid) = model_project {
                        resolved_project = Some(pid);
                    } else {
                        ask_candidates = Some(candidates);
                    }
                }
                ProjectMatch::None => {
                    if model_project.is_some() {
                        resolved_project = model_project;
                    } else if model_project_needed && !ctx.projects.is_empty() {
                        ask_candidates = Some(
                            ctx.projects
                                .iter()
                                .map(|p| ProjectCandidate {
                                    id: p.id.clone(),
                                    name: p.name.clone(),
                                })
                                .collect(),
                        );
                    }
                }
            }
        }

        let ms = now() - r0;
        let r = Route {
            kind: "item".into(),
            confidence: 1.0,
            signals: vec!["explicit".into()],
            title: title.clone(),
            title_fallback,
            goal: goal.clone(),
            project: resolved_project.clone(),
            project_needed: ask_candidates.is_some(),
            explicit_no_project,
            tag_ids: tag_ids.clone(),
            why: why.into(),
            ..Route::default()
        };
        let d = decide::Decision {
            kind: "item".into(),
            guard: Some(guard),
            offers: vec![],
        };
        let mut step = route_step(&r, Some(&d), ms);
        stamp_route_step(
            &mut step,
            ref_source,
            if ask_candidates.is_some() {
                ThreadRouteDelivery::Inline
            } else {
                ThreadRouteDelivery::ItemSingle
            },
            usize::from(ask_candidates.is_none()),
        );
        lock(steps).route = Some(step.clone());
        let info = RouteInfo {
            kind: if ask_candidates.is_some() {
                "answer".into()
            } else {
                "item".into()
            },
            model_kind: "item".into(),
            guard: Some(guard.into()),
            confidence: Some(1.0),
            signals: r.signals.clone(),
            ms,
            project: resolved_project,
            tags: tag_ids.clone(),
            step_json: Some(step),
            ..Default::default()
        };

        if let Some(candidates) = ask_candidates {
            let offer = Offer {
                title,
                goal,
                bot: explicit_bot.as_ref().map(|b| b.id.clone()),
                relations: extra_relations
                    .iter()
                    .map(|(item, kind, why, source)| RouteRelation {
                        item: item.clone(),
                        kind: *kind,
                        why: why.clone(),
                        source: Some(source.clone()),
                    })
                    .collect(),
                title_fallback,
                ..Offer::default()
            };
            record_route_metric(ref_source, ThreadRouteDelivery::Inline);
            return self.commit_project_offer(
                task,
                lease,
                text,
                files,
                &offer,
                &tag_ids,
                &candidates,
                &info,
                steps,
                t0,
            );
        }

        record_route_metric(ref_source, ThreadRouteDelivery::ItemSingle);
        record_route_split_tasks(1);
        self.execute_item(
            task,
            lease,
            text,
            files,
            user,
            mentions,
            &r,
            extra_relations,
            explicit_bot,
            conv.start,
            &info,
            steps,
            t0,
        )
    }

    fn resolve_step8_project_or_offer(
        &self,
        ws: &str,
        text: &str,
        r: &mut Route,
        info: &mut RouteInfo,
        steps: &Mutex<Steps>,
    ) -> Result<Option<Vec<ProjectCandidate>>> {
        if r.explicit_no_project {
            r.project = None;
            info.project = None;
            patch_route_step(info, steps, |step| {
                step.insert("project".into(), Value::Null);
            });
            return Ok(None);
        }
        let inferred = self.infer_project(ws, text)?;
        match inferred {
            ProjectMatch::Matched { project_id, .. } => {
                let step_project = json!(project_id);
                r.project = Some(project_id.clone());
                info.project = Some(project_id);
                patch_route_step(info, steps, |step| {
                    step.insert("project".into(), step_project.clone());
                });
                Ok(None)
            }
            ProjectMatch::Ambiguous { candidates, .. }
                if r.project.is_none() && !r.explicit_no_project =>
            {
                info.kind = "answer".into();
                info.guard = Some("project".into());
                patch_route_step(info, steps, |step| {
                    step.insert("kind".into(), json!("answer"));
                    step.insert("guard".into(), json!("project"));
                });
                Ok(Some(candidates))
            }
            _ if r.project.is_none() && !r.explicit_no_project && r.project_needed => {
                let candidates: Vec<ProjectCandidate> = self
                    .store()
                    .projects(ws)?
                    .into_iter()
                    .filter(|p| !p.archived)
                    .map(|p| ProjectCandidate {
                        id: p.id,
                        name: p.name,
                    })
                    .collect();
                if candidates.is_empty() {
                    Ok(None)
                } else {
                    info.kind = "answer".into();
                    info.guard = Some("project".into());
                    patch_route_step(info, steps, |step| {
                        step.insert("kind".into(), json!("answer"));
                        step.insert("guard".into(), json!("project"));
                    });
                    Ok(Some(candidates))
                }
            }
            _ => Ok(None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_project_offer(
        &self,
        task: &ThreadTask,
        lease: &str,
        text: &str,
        files: &[FileRef],
        offer: &Offer,
        tag_ids: &[String],
        candidates: &[ProjectCandidate],
        info: &RouteInfo,
        steps: &Mutex<Steps>,
        t0: i64,
    ) -> Result<()> {
        let ws = &task.workspace_id;
        let mid = &task.origin_message_id;
        let mut m = Map::new();
        m.insert("chat".into(), json!(text));
        if !files.is_empty() {
            m.insert("chatFiles".into(), json!(files));
        }
        m.insert("origin".into(), json!(mid));
        m.insert("run".into(), json!(task.id));
        m.insert("run_receipt".into(), json!(true));
        if let Some(ref r) = task.reply_to_message_id {
            m.insert("reply_to".into(), json!(r));
        }
        m.insert(
            "offers".into(),
            self.offers_meta_with(
                ws,
                std::slice::from_ref(offer),
                None,
                tag_ids,
                true,
                candidates,
            )?,
        );
        m.insert("steps".into(), lock(steps).json(now() - t0));
        let meta = Value::Object(m);

        let names: Vec<&str> = candidates.iter().map(|c| c.name.as_str()).collect();
        let reply_text = if names.is_empty() {
            steve_i18n::t!("core.thread.offer_pick_project_empty", title = offer.title)
        } else {
            steve_i18n::t!(
                "core.thread.offer_pick_project",
                title = offer.title,
                projects = names.join(" / ")
            )
        };

        let committed = self.commit_simple(
            task,
            lease,
            false,
            "answered",
            Some(&reply_text),
            None,
            meta.clone(),
            info,
            Some("offer_project"),
            None,
            ReceiptDispatch::NoDispatch,
            None,
            None,
        )?;
        if let CommitOutcome::Committed {
            reply_message_id: Some(ref id),
            ..
        } = committed
        {
            self.after_inline_commit(ws, task, id, &meta)?;
        }
        Ok(())
    }
}

/// Applies the same field updates to `info.step_json` and `lock(steps).route` so persisted reply
/// metadata stays aligned with Step 8 route overrides.
fn patch_route_step(
    info: &mut RouteInfo,
    steps: &Mutex<Steps>,
    mut patch: impl FnMut(&mut Map<String, Value>),
) {
    if let Some(step) = info.step_json.as_mut().and_then(Value::as_object_mut) {
        patch(step);
    }
    if let Some(step) = lock(steps).route.as_mut().and_then(Value::as_object_mut) {
        patch(step);
    }
}

fn format_item_goal(route_goal: &str, text: &str) -> String {
    let trimmed = route_goal.trim();
    if !trimmed.is_empty() && trimmed != text.trim() {
        format!("{trimmed}\n\n（用户原话：{text}）")
    } else {
        text.to_string()
    }
}
fn with_earlier(text: &str, history: &[Said]) -> String {
    match history.iter().rev().find(|m| m.author != "me") {
        Some(m) if !m.text.trim().is_empty() => format!(
            "{text}\n\n（Steve 上一条回复如下。只有用户这句话沿用它时（如“按这个方案”“就按你说的改”）才照它改，否则忽略：\n{}）",
            js_head(m.text.trim(), 6000)
        ),
        _ => text.to_string(),
    }
}

fn listed(d: &crate::changes::Drafted) -> String {
    let mut lines: Vec<String> = d
        .current
        .iter()
        .take(20)
        .map(|(k, v)| format!("- {k}：{v}"))
        .collect();
    if d.current.len() > 20 {
        lines.push(format!("- ……还有 {} 项", d.current.len() - 20));
    }
    lines.join("\n")
}

fn config_reply(
    ask: bool,
    ds: &[crate::changes::Drafted],
    outcome: &crate::changes::ConfigAutoApplyOutcome,
) -> (String, Option<Value>) {
    if ask {
        let parts: Vec<String> = ds
            .iter()
            .map(|d| format!("「{}」现在是：\n{}", d.title, listed(d)))
            .collect();
        return (
            format!(
                "{}\n\n要改的话直接说改成什么，我起草好给你确认。",
                parts.join("\n\n")
            ),
            None,
        );
    }
    let drafted: Vec<&Value> = ds.iter().filter_map(|d| d.proposal.as_ref()).collect();
    let unchanged: Vec<String> = ds
        .iter()
        .filter(|d| d.proposal.is_none())
        .map(|d| {
            let now = listed(d);
            if now.is_empty() {
                format!("我没看出要改「{}」的哪一项，换个说法试试？", d.title)
            } else {
                format!(
                    "我没看出要改「{}」的哪一项，换个说法试试？现在是：\n{now}",
                    d.title
                )
            }
        })
        .collect();
    let is_applied = |p: &Value| {
        p["id"]
            .as_str()
            .is_some_and(|id| outcome.applied.iter().any(|a| a == id))
    };
    let refusal_for = |p: &Value| -> Option<&str> {
        p["id"].as_str().and_then(|id| {
            outcome
                .refused
                .iter()
                .find(|r| r.id == id)
                .map(|r| r.reason.as_str())
        })
    };
    let done: Vec<&str> = ds
        .iter()
        .filter(|d| d.proposal.as_ref().is_some_and(is_applied))
        .map(|d| d.title.as_str())
        .collect();
    let refused_lines: Vec<String> = ds
        .iter()
        .filter_map(|d| {
            let reason = d.proposal.as_ref().and_then(refusal_for)?;
            Some(steve_i18n::t!(
                "core.draft.reply.refused",
                title = d.title,
                reason = reason
            ))
        })
        .collect();
    let todo: Vec<&str> = ds
        .iter()
        .filter(|d| {
            d.proposal
                .as_ref()
                .is_some_and(|p| !is_applied(p) && refusal_for(p).is_none())
        })
        .map(|d| d.title.as_str())
        .collect();
    let done_text = match done.as_slice() {
        [] => String::new(),
        [t] => format!("已经改好了「{t}」，不对的话在卡片上撤销："),
        many => format!(
            "已经改好了 {} 处（{}），不对的话在卡片上撤销：",
            many.len(),
            many.iter()
                .map(|t| format!("「{t}」"))
                .collect::<Vec<_>>()
                .join("")
        ),
    };
    let refused_text = refused_lines.join("\n");
    let todo_text = match todo.as_slice() {
        [] => String::new(),
        [t] if done.is_empty() && refused_lines.is_empty() => {
            format!("这是配置改动，我起草好了，确认后应用到「{t}」：")
        }
        [t] => format!("「{t}」的改动起草好了，确认后应用："),
        many => format!(
            "这是配置改动，我起草好了 {} 处，确认后分别应用：",
            many.len()
        ),
    };
    let head = [done_text, refused_text, todo_text]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let text = std::iter::once(head)
        .chain(unchanged)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut meta = match drafted.as_slice() {
        [] => None,
        [p] => Some(json!({"proposal": p})),
        many => Some(json!({"proposals": many})),
    };
    if let Some(m) = meta.as_mut().filter(|_| !outcome.applied.is_empty()) {
        m["cfg_state"] = Value::Object(
            outcome
                .applied
                .iter()
                .map(|id| (id.clone(), json!("applied")))
                .collect(),
        );
    }
    (text, meta)
}

#[cfg(test)]
mod goal_tick_stop_tests {
    use super::*;
    use crate::repo::WS;
    use crate::testkit::Kit;
    use steve_store::thread as store_thread;

    #[test]
    fn commit_stopped_on_goal_tick_writes_no_main_chat_message() {
        let k = Kit::new();
        let store = k.db().store();
        let queued = store
            .write(|w| {
                store_thread::enqueue_goal_tick_task(
                    w,
                    WS,
                    "u1",
                    "td_g1",
                    r#"{"goal_id":"td_g1","triggers":["step_done:td_s1"]}"#,
                    1_000,
                )
            })
            .unwrap();
        let claimed = store
            .write(|w| store_thread::claim_head(w, WS, super::super::MAIN, "lease_stop", 1_010))
            .unwrap()
            .expect("queued GoalTick claimed");
        assert_eq!(claimed.id, queued.id);
        assert_eq!(
            claimed.turn_cause,
            steve_types::TurnCause::GoalTick.as_str()
        );

        let before_msgs = k.core.store().messages(WS).unwrap().len();
        k.core
            .commit_stopped(
                &claimed,
                "lease_stop",
                &Mutex::new(Steps::default()),
                1_010,
                &RouteInfo::default(),
            )
            .unwrap();

        let after_msgs = k.core.store().messages(WS).unwrap().len();
        assert_eq!(
            after_msgs, before_msgs,
            "stopping a GoalTick must not post any visible chat reply"
        );
        let final_task = store
            .read(|r| store_thread::task_by_id(r, &claimed.id))
            .unwrap()
            .unwrap();
        assert_eq!(final_task.status, "settled");
        let receipt = store
            .read(|r| store_thread::receipt_by_task(r, &claimed.id))
            .unwrap()
            .expect("settled receipt present");
        assert_eq!(receipt.outcome, "stopped");
        assert!(receipt.reply_message_id.is_none());
    }
}
