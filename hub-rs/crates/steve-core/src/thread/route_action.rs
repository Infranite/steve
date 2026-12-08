//! Deterministic item-state routing delivery (`deliver_item_refs`) and
//! conversation card follow-up actions (`POST /api/thread/:id/route-action`).

use super::handle::RouteInfo;
use super::offer::{ThreadItem, not_found};
use super::{Steps, lock, record_route_metric, record_route_override, stamp_route_step};
use crate::Core;
use crate::cycle::{CLOSED, CLOSING};
use crate::error::{CoreError, Result};
use crate::repo::FileRef;
use crate::util::now;
use serde_json::{Map, Value, json};
use std::sync::Mutex;
use steve_store::{ReceiptDispatch, ThreadTask, thread};
use steve_types::{
    CloseKind, ItemRelationKind, OfferRelation, ThreadCancelledChoice, ThreadCancelledRoute,
    ThreadCycleReopen, ThreadCycleReopenState, ThreadRouteAction, ThreadRouteActionResponse,
    ThreadRouteDelivery, ThreadRouteRefSource, ThreadSupplementSummary,
};

impl Core {
    /// Deterministically delivers a conversation supplement/reference to one or more verified
    /// workspace items according to each item's current lifecycle state:
    /// - Open (`Ready | Active | Paused | Closing(Complete)`): append verbatim to current cycle.
    /// - Closed (`completed` / `failed`): start a new cycle with verbatim text + undoable card + `From` link.
    /// - Cancelled (`closed(cancelled)` / `closing(cancel)`): emit prompt card (reopen vs create new).
    /// - `Closing(Fail)`: ask the owner to wait for closing settlement without creating duplicates.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn deliver_item_refs(
        &self,
        task: &ThreadTask,
        lease: &str,
        text: &str,
        files: &[FileRef],
        user: Option<&str>,
        targets: &[String],
        extra_relations: &[(String, ItemRelationKind, String, String)],
        ref_source: ThreadRouteRefSource,
        info: &mut RouteInfo,
        steps: &Mutex<Steps>,
        t0: i64,
    ) -> Result<()> {
        let ws = task.workspace_id.as_str();
        let mid = task.origin_message_id.as_str();
        let db = self.store();
        let actor = user.unwrap_or("me");

        let mut unique_targets: Vec<String> = Vec::with_capacity(targets.len());
        for raw in targets {
            let norm = raw.trim().trim_start_matches('#').to_uppercase();
            if !norm.is_empty() && !unique_targets.contains(&norm) {
                unique_targets.push(norm);
            }
        }
        if unique_targets.is_empty() {
            return Err(CoreError::Status(
                400,
                steve_i18n::t!("core.error.invalid", fields = "refs"),
            ));
        }

        self.phase_in(
            ws,
            (task.space != super::MAIN).then_some(task.space.as_str()),
            Some(mid),
            "supplement",
        );
        let step_idx = Steps::begin(
            steps,
            "supplement",
            json!({
                "items": unique_targets,
                "ref_source": ref_source,
                "files": files.len(),
            }),
        );

        // Pre-validate every target item before mutating any item so missing/cross-workspace
        // references fail atomically without partially supplementing earlier items.
        let mut resolved_items = Vec::with_capacity(unique_targets.len());
        for id in &unique_targets {
            let Some(item) = db
                .item(id)?
                .filter(|i| i.workspace_id == ws && i.kind == "task")
            else {
                Steps::end(
                    steps,
                    step_idx,
                    Err::<(), _>(CoreError::Status(
                        404,
                        steve_i18n::t!("core.item.not_found"),
                    )),
                    |_| json!({}),
                )?;
                unreachable!();
            };
            resolved_items.push(item);
        }

        let extra_offer_relations: Vec<OfferRelation> = extra_relations
            .iter()
            .map(|(target, kind, reason, source)| OfferRelation {
                item_id: target.clone().into(),
                kind: *kind,
                reason: (!reason.is_empty()).then(|| reason.clone()),
                source: (!source.is_empty()).then(|| source.clone()),
            })
            .collect();

        let (summary, truncated) = super::make_card_summary(text);
        let mut supplement_summaries: Vec<ThreadSupplementSummary> = Vec::new();
        let mut cycle_reopens: Vec<ThreadCycleReopen> = Vec::new();
        let mut cancelled_routes: Vec<ThreadCancelledRoute> = Vec::new();
        let mut ack_lines: Vec<String> = Vec::new();
        let mut first_disp: Option<(String, String)> = None;
        let mut primary_delivery: Option<ThreadRouteDelivery> = None;
        let single_target = resolved_items.len() == 1;

        for item in &resolved_items {
            let id = item.id.as_str();
            let slot = if single_target {
                String::new()
            } else {
                format!("ref:{id}")
            };
            let item_extra_relations: Vec<OfferRelation> = extra_offer_relations
                .iter()
                .filter(|r| r.item_id.as_str() != id)
                .cloned()
                .collect();

            let mut tx = self.tx();
            let item = tx.own_task(ws, id)?;

            let is_fail_closing = item.phase == CLOSING
                && item
                    .closing
                    .as_ref()
                    .is_some_and(|c| c.kind == CloseKind::Fail);
            if is_fail_closing {
                ack_lines.push(steve_i18n::t!("core.thread.item_closing_wait", id = id));
                record_route_metric(ref_source, ThreadRouteDelivery::Ask);
                primary_delivery.get_or_insert(ThreadRouteDelivery::Ask);
                continue;
            }

            let is_cancelled = (item.phase == CLOSED
                && item.outcome.as_deref() == Some("cancelled"))
                || (item.phase == CLOSING
                    && item
                        .closing
                        .as_ref()
                        .is_some_and(|c| c.kind == CloseKind::Cancel));
            if is_cancelled {
                cancelled_routes.push(ThreadCancelledRoute {
                    item_id: id.into(),
                    item_title: item.title.clone(),
                    origin_message_id: mid.to_string(),
                    summary: summary.clone(),
                    truncated,
                    state: ThreadCancelledChoice::Open,
                    result_item_id: None,
                    extra_relations: item_extra_relations,
                });
                ack_lines.push(steve_i18n::t!("core.thread.cancelled_ask", id = id));
                record_route_metric(ref_source, ThreadRouteDelivery::CancelledPrompt);
                primary_delivery.get_or_insert(ThreadRouteDelivery::CancelledPrompt);
                continue;
            }

            if item.phase == CLOSED {
                let prev_cycle = item.cycle;
                let prev_outcome = item
                    .outcome
                    .clone()
                    .unwrap_or_else(|| "completed".to_string());
                let prev_delivery_revision = item.delivery_revision;
                let prev_acceptance = item.acceptance.clone();
                let prev_closed_at = item.closed_at;
                let prev_closed_reason = item.closed_reason.clone();
                let prev_archived = item.archived;

                let reopened = tx.start_new_cycle(id, actor, None)?;
                let _ = tx.ensure_cwd(id);

                let reopen_reason = steve_i18n::t!(
                    "core.relation.reopen_from_cycle",
                    prev = prev_cycle,
                    next = reopened.cycle
                );
                let _ = tx.add_item_relation(
                    ws,
                    id,
                    id,
                    ItemRelationKind::From,
                    &reopen_reason,
                    ref_source.as_str(),
                    actor,
                    Some(json!({
                        "prev_cycle": prev_cycle,
                        "new_cycle": reopened.cycle,
                        "origin_message_id": mid,
                    })),
                )?;
                let added_relations = tx.apply_item_relations(ws, id, extra_relations, actor);
                let disp_id = tx.forward_slot(id, text, files, mid, &slot)?;

                cycle_reopens.push(ThreadCycleReopen {
                    item_id: id.into(),
                    item_title: reopened.title.clone(),
                    prev_cycle,
                    new_cycle: reopened.cycle,
                    prev_outcome,
                    prev_delivery_revision,
                    prev_acceptance,
                    prev_closed_at,
                    prev_closed_reason,
                    prev_archived,
                    summary: summary.clone(),
                    truncated,
                    state: ThreadCycleReopenState::Active,
                    extra_relations: added_relations,
                });
                ack_lines.push(steve_i18n::t!(
                    "core.thread.reopened_cycle",
                    id = id,
                    cycle = reopened.cycle
                ));
                if first_disp.is_none() {
                    first_disp = Some((id.to_string(), disp_id));
                }
                record_route_metric(ref_source, ThreadRouteDelivery::SupplementNewCycle);
                primary_delivery.get_or_insert(ThreadRouteDelivery::SupplementNewCycle);
            } else {
                let _ = tx.apply_item_relations(ws, id, extra_relations, actor);
                let disp_id = tx.forward_slot(id, text, files, mid, &slot)?;
                supplement_summaries.push(ThreadSupplementSummary {
                    item_id: id.into(),
                    item_title: item.title.clone(),
                    summary: summary.clone(),
                    truncated,
                });
                ack_lines.push(if truncated {
                    steve_i18n::t!("core.thread.supplemented_full", id = id)
                } else {
                    steve_i18n::t!("core.thread.supplemented", id = id)
                });
                if first_disp.is_none() {
                    first_disp = Some((id.to_string(), disp_id));
                }
                record_route_metric(ref_source, ThreadRouteDelivery::SupplementActive);
                primary_delivery.get_or_insert(ThreadRouteDelivery::SupplementActive);
            }
        }

        let delivery = primary_delivery.unwrap_or(ThreadRouteDelivery::SupplementActive);
        if let Some(step) = lock(steps).route.as_mut() {
            stamp_route_step(step, ref_source, delivery, unique_targets.len());
        } else {
            let mut step = json!({
                "kind": "supplement",
                "modelKind": "supplement",
                "confidence": 1.0,
                "signals": ["structured"],
                "guard": info.guard,
                "refItems": unique_targets,
                "ms": now() - t0,
            });
            stamp_route_step(&mut step, ref_source, delivery, unique_targets.len());
            lock(steps).route = Some(step);
        }

        Steps::end(
            steps,
            step_idx,
            Ok::<_, CoreError>(json!({
                "delivered": first_disp.is_some(),
                "reopened": cycle_reopens.len(),
                "cancelled": cancelled_routes.len(),
            })),
            |v| v.clone(),
        )?;

        info.kind = if cancelled_routes.is_empty() && first_disp.is_some() {
            "supplement".into()
        } else {
            "ask".into()
        };
        let mut meta = Map::new();
        meta.insert("origin".into(), json!(mid));
        meta.insert("ref_source".into(), json!(ref_source));
        if !supplement_summaries.is_empty() {
            meta.insert("supplement_summaries".into(), json!(supplement_summaries));
        }
        if !cycle_reopens.is_empty() {
            meta.insert("cycle_reopens".into(), json!(cycle_reopens));
        }
        if !cancelled_routes.is_empty() {
            meta.insert("cancelled_routes".into(), json!(cancelled_routes));
        }
        meta.insert("steps".into(), lock(steps).json(now() - t0));

        let ack_text = ack_lines.join("\n");
        let reply_item_id =
            (single_target && first_disp.is_some()).then(|| unique_targets[0].as_str());
        let receipt_item_id = first_disp
            .as_ref()
            .map(|(id, _)| id.as_str())
            .or_else(|| unique_targets.first().map(String::as_str));
        let (outcome, dispatch) = match &first_disp {
            Some((_, disp_id)) => ("handed_off", ReceiptDispatch::Dispatched(disp_id.as_str())),
            None => ("answered", ReceiptDispatch::NoDispatch),
        };
        self.commit_simple(
            task,
            lease,
            false,
            outcome,
            Some(&ack_text),
            reply_item_id,
            Value::Object(meta),
            info,
            None,
            receipt_item_id,
            dispatch,
            None,
            None,
        )?;
        Ok(())
    }

    /// Handles interactive actions from cycle-reopen and cancelled-item routing cards
    /// (`POST /api/thread/:id/route-action`) serialized under `self.0.thread.acting`.
    pub fn thread_route_action(
        &self,
        ws: &str,
        msg_id: &str,
        item_id: &str,
        action: ThreadRouteAction,
        by: Option<&str>,
    ) -> Result<ThreadRouteActionResponse> {
        let _one = lock(&self.0.thread.acting);
        let msg = self
            .store()
            .message(msg_id)?
            .filter(|m| m.workspace_id == ws)
            .ok_or_else(not_found)?;
        let actor = by.unwrap_or("me");

        match action {
            ThreadRouteAction::UndoReopen => {
                let mut reopens: Vec<ThreadCycleReopen> = msg
                    .meta
                    .get("cycle_reopens")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                let pos = reopens
                    .iter()
                    .position(|r| r.item_id.as_str() == item_id)
                    .ok_or_else(|| {
                        CoreError::Status(400, steve_i18n::t!("core.thread.route_action_no_reopen"))
                    })?;
                if reopens[pos].state == ThreadCycleReopenState::Undone {
                    return Err(CoreError::Status(
                        409,
                        steve_i18n::t!("core.thread.route_action_already"),
                    ));
                }
                let reopen = reopens[pos].clone();
                let origin_mid = msg
                    .meta
                    .get("origin")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| msg.id.clone());

                let lw = steve_store::LifecycleWrite {
                    phase: CLOSED,
                    cycle: reopen.prev_cycle,
                    delivery_revision: reopen.prev_delivery_revision,
                    outcome: Some(reopen.prev_outcome.clone()),
                    acceptance: reopen.prev_acceptance.clone(),
                    closing: None,
                    closed_at: reopen.prev_closed_at,
                    closed_reason: reopen.prev_closed_reason.clone(),
                };
                {
                    let mut tx = self.tx();
                    tx.undo_cycle_reopen_in(
                        ws,
                        item_id,
                        &lw,
                        reopen.prev_archived,
                        reopen.new_cycle,
                        &origin_mid,
                        &reopen.extra_relations,
                        actor,
                    )?;
                }

                reopens[pos].state = ThreadCycleReopenState::Undone;
                self.store()
                    .message_patch_meta(&msg.id, &json!({ "cycle_reopens": reopens }))?;
                self.said(ws, &msg.space, &msg.id);
                record_route_override("undo_reopen");
                Ok(ThreadRouteActionResponse {
                    ok: true,
                    item_id: item_id.into(),
                    state: "undone".into(),
                    result_item_id: None,
                })
            }
            ThreadRouteAction::Reopen => {
                let mut routes: Vec<ThreadCancelledRoute> = msg
                    .meta
                    .get("cancelled_routes")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                let pos = routes
                    .iter()
                    .position(|r| r.item_id.as_str() == item_id)
                    .ok_or_else(|| {
                        CoreError::Status(
                            400,
                            steve_i18n::t!("core.thread.route_action_no_cancelled"),
                        )
                    })?;
                if routes[pos].state != ThreadCancelledChoice::Open {
                    return Err(CoreError::Status(
                        409,
                        steve_i18n::t!("core.thread.route_action_already"),
                    ));
                }
                let origin_mid = routes[pos].origin_message_id.clone();
                let om = self
                    .store()
                    .message(&origin_mid)?
                    .filter(|m| m.workspace_id == ws)
                    .ok_or_else(not_found)?;
                let files: Vec<FileRef> = om
                    .meta
                    .get("files")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                let extra_rels = decode_extra_relations(&routes[pos].extra_relations);
                let slot = format!("cancelled_reopen:{item_id}");
                {
                    let mut tx = self.tx();
                    let item = tx.own_task(ws, item_id)?;
                    if item.phase == CLOSING {
                        return Err(CoreError::Status(
                            409,
                            steve_i18n::t!("core.thread.item_closing_wait", id = item_id),
                        ));
                    }
                    if item.phase == CLOSED {
                        let prev_cycle = item.cycle;
                        let reopened = tx.start_new_cycle(item_id, actor, None)?;
                        let _ = tx.ensure_cwd(item_id);
                        let reason = steve_i18n::t!(
                            "core.relation.reopen_from_cycle",
                            prev = prev_cycle,
                            next = reopened.cycle
                        );
                        let _ = tx.add_item_relation(
                            ws,
                            item_id,
                            item_id,
                            ItemRelationKind::From,
                            &reason,
                            "structured",
                            actor,
                            Some(json!({
                                "prev_cycle": prev_cycle,
                                "new_cycle": reopened.cycle,
                                "origin_message_id": om.id,
                            })),
                        )?;
                    }
                    if !extra_rels.is_empty() {
                        let _ = tx.apply_item_relations(ws, item_id, &extra_rels, actor);
                    }
                    let _ = tx.forward_slot(item_id, &om.text, &files, &om.id, &slot)?;
                }

                routes[pos].state = ThreadCancelledChoice::Reopened;
                routes[pos].result_item_id = Some(item_id.into());
                self.store()
                    .message_patch_meta(&msg.id, &json!({ "cancelled_routes": routes }))?;
                self.said(ws, &msg.space, &msg.id);
                record_route_override("cancelled_reopen");
                Ok(ThreadRouteActionResponse {
                    ok: true,
                    item_id: item_id.into(),
                    state: "reopened".into(),
                    result_item_id: Some(item_id.into()),
                })
            }
            ThreadRouteAction::CreateNew => {
                let mut routes: Vec<ThreadCancelledRoute> = msg
                    .meta
                    .get("cancelled_routes")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                let pos = routes
                    .iter()
                    .position(|r| r.item_id.as_str() == item_id)
                    .ok_or_else(|| {
                        CoreError::Status(
                            400,
                            steve_i18n::t!("core.thread.route_action_no_cancelled"),
                        )
                    })?;
                if routes[pos].state != ThreadCancelledChoice::Open {
                    return Err(CoreError::Status(
                        409,
                        steve_i18n::t!("core.thread.route_action_already"),
                    ));
                }
                let origin_mid = routes[pos].origin_message_id.clone();
                let om = self
                    .store()
                    .message(&origin_mid)?
                    .filter(|m| m.workspace_id == ws)
                    .ok_or_else(not_found)?;
                let files: Vec<FileRef> = om
                    .meta
                    .get("files")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                let orig = self.tx().own_task(ws, item_id)?;
                let project = match orig.project_id.as_deref() {
                    Some(pid) => self
                        .store()
                        .project(Some(pid))?
                        .filter(|p| p.workspace_id == ws && !p.archived)
                        .map(|p| p.id),
                    None => None,
                };
                let extra_rels = decode_extra_relations(&routes[pos].extra_relations);
                let deps = super::handle::merge_blocking_deps(ws, self.store(), &[], &extra_rels);

                let slot = format!("cancelled_new:{item_id}");
                let (new_item, already, _disp_id) = self.thread_item_once_slot(ThreadItem {
                    ws,
                    origin: &om.id,
                    dispatch_slot: &slot,
                    title: super::title::fallback_title(&om.text),
                    title_fallback: true,
                    goal: om.text.clone(),
                    project: Some(project),
                    deps,
                    files,
                    start: true,
                    by: by.map(str::to_owned),
                    ..Default::default()
                })?;

                if !already {
                    let from_reason = steve_i18n::t!("core.relation.from_cancelled", id = item_id);
                    let _ = self.add_item_relation(
                        ws,
                        &new_item.id,
                        item_id,
                        ItemRelationKind::From,
                        &from_reason,
                        "structured",
                        actor,
                        None,
                    );
                    if !extra_rels.is_empty() {
                        self.apply_item_relations(ws, &new_item.id, &extra_rels, actor);
                    }
                    record_route_override("cancelled_create_new");
                }

                routes[pos].state = ThreadCancelledChoice::CreatedNew;
                routes[pos].result_item_id = Some(new_item.id.clone().into());
                self.store()
                    .message_patch_meta(&msg.id, &json!({ "cancelled_routes": routes }))?;
                self.said(ws, &msg.space, &msg.id);
                Ok(ThreadRouteActionResponse {
                    ok: true,
                    item_id: item_id.into(),
                    state: "created_new".into(),
                    result_item_id: Some(new_item.id.into()),
                })
            }
        }
    }
}

fn decode_extra_relations(
    extra: &[OfferRelation],
) -> Vec<(String, ItemRelationKind, String, String)> {
    extra
        .iter()
        .map(|r| {
            (
                r.item_id.as_str().to_owned(),
                r.kind,
                r.reason.clone().unwrap_or_default(),
                r.source.clone().unwrap_or_else(|| "structured".to_string()),
            )
        })
        .collect()
}

impl crate::Tx<'_> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn undo_cycle_reopen_in(
        &mut self,
        ws: &str,
        item_id: &str,
        lw: &steve_store::LifecycleWrite,
        prev_archived: bool,
        new_cycle: i64,
        origin_mid: &str,
        extra_relations: &[OfferRelation],
        actor: &str,
    ) -> Result<()> {
        let db = self.db().clone();
        let undone_sessions = db.store().write::<_, CoreError>(|w| {
            let item = steve_store::item_get_in(w, item_id)?
                .filter(|i| i.workspace_id == ws && i.kind == "task")
                .ok_or_else(not_found)?;
            let has_cycle_progress = steve_store::has_cycle_progress_in(w, item_id, new_cycle)?;
            if item.cycle != new_cycle
                || item.phase == CLOSED
                || item.phase == CLOSING
                || item.delivery_revision > 0
                || has_cycle_progress
            {
                return Err(CoreError::Status(
                    409,
                    steve_i18n::t!("core.thread.undo_reopen_progressed", id = item_id),
                ));
            }
            for rel in extra_relations {
                if rel.kind == ItemRelationKind::Blocks {
                    let _ = steve_store::dep_remove_in(w, item_id, rel.item_id.as_str())?;
                } else {
                    let _ = steve_store::remove_link_in(
                        w,
                        ws,
                        item_id,
                        rel.item_id.as_str(),
                        rel.kind,
                    )?;
                }
            }
            let _ = steve_store::remove_cycle_reopen_from_in(w, ws, item_id, new_cycle)?;
            let _ = steve_store::delete_dependency_waits_from_cycle_in(w, item_id, new_cycle)?;
            let _ = thread::take_forwarded(w, item_id)?;
            let _ = steve_store::delete_deferred_openings_in(w, item_id, new_cycle)?;

            // Match `item_dependencies_completion_gate` so an unrelated unfinished prerequisite
            // added during the reopened cycle yields a clean 409 (and rolls back above cleanup)
            // instead of aborting the statement as 500.
            let gated_completion = lw.phase == CLOSED
                && lw.outcome.as_deref() == Some("completed")
                && lw.acceptance.as_deref() != Some("owner");
            if gated_completion && steve_store::has_open_deps_in(w, item_id)? {
                return Err(CoreError::Status(
                    409,
                    steve_i18n::t!("core.thread.undo_reopen_progressed", id = item_id),
                ));
            }

            steve_store::lifecycle_write_in(w, item_id, lw)?;
            if prev_archived {
                steve_store::item_set_archived_in(w, item_id, true)?;
            }
            let ts = now();
            let _ = steve_store::bot_dispatch::cancel_dispatch(w, ws, item_id)?;
            let _ = steve_store::bot_dispatch::clear_wait(w, item_id)?;
            let _ = steve_store::decision_repo::expire_open_for_item(
                w,
                item_id,
                &json!({ "undone": true }),
            )?;
            let _ =
                thread::release_dispatch_by_origin_slot(w, ws, origin_mid, "append_item", "", ts)?;
            let _ = thread::release_dispatch_by_origin_slot(
                w,
                ws,
                origin_mid,
                "append_item",
                &format!("ref:{item_id}"),
                ts,
            )?;
            let sessions = steve_store::retire_undone_cycle_sessions_in(w, item_id, new_cycle)?;
            Ok(sessions)
        })?;
        self.c.cancel_inflight_dispatch(item_id);
        for (sid, active) in undone_sessions {
            if active {
                self.end_and_release(&sid)?;
            }
        }
        let tl_text = steve_i18n::t!("core.thread.undo_reopen_timeline", cycle = new_cycle);
        db.timeline_add(item_id, actor, "sys", &tl_text, None)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::WS;
    use crate::testkit::Kit;
    use crate::thread::MAIN;
    use steve_store::{SubmitInput, thread};

    fn has_han(s: &str) -> bool {
        s.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
    }

    #[test]
    fn deliver_item_refs_and_multi_task_offers_are_localized_in_en_and_zh() {
        for locale in [steve_i18n::EN, steve_i18n::ZH_CN] {
            let k = Kit::new();
            let active_id = k.item("run", "Active", None);
            let truncated_id = k.item("run", "Truncated", None);
            let closed_id = k.item("done", "Closed", None);
            let cancel_id = k.item("drop", "Cancelled", None);
            let closing_id = k.item("run", "ClosingFail", None);
            let closing_json = serde_json::to_string(&steve_types::CloseRequest {
                kind: steve_types::CloseKind::Fail,
                reason: "boom".into(),
                by: "me".into(),
                at: steve_store::now(),
                frozen_revision: 1,
                scope_revision: 1,
                ..Default::default()
            })
            .unwrap();
            steve_store::core_fixture::item(
                k.db().store(),
                &closing_id,
                steve_store::core_fixture::ItemState::Phase("closing"),
            );
            steve_store::core_fixture::item(
                k.db().store(),
                &closing_id,
                steve_store::core_fixture::ItemState::Closing(&closing_json),
            );

            let run_case = |targets: Vec<String>, text: &str| -> String {
                let lease = steve_store::uid("lease");
                let sub_key = crate::util::uid("sub");
                let digest = crate::util::uid("dig");
                let task = k
                    .db()
                    .store()
                    .write(|w| {
                        thread::submit_message(
                            w,
                            &SubmitInput {
                                ws: WS,
                                space: MAIN,
                                actor_key: "",
                                submit_key: &sub_key,
                                payload_digest: &digest,
                                text,
                                item_id: None,
                                meta: &json!({}),
                                user_id: Some("me"),
                                project_id: None,
                                conv_json: None,
                                to_item: None,
                                to_reply_to: None,
                                ref_item_ids: &[],
                                refs_json: None,
                                file_ids: &[],
                                files_json: None,
                                mentions_json: None,
                                enqueue_task: true,
                                dedup_in_flight: false,
                                validate_refs: true,
                            },
                        )?;
                        Ok::<_, steve_store::StoreError>(
                            thread::claim_head(w, WS, MAIN, &lease, now())?.expect("claimed task"),
                        )
                    })
                    .unwrap();

                let mut info = RouteInfo {
                    kind: "supplement".into(),
                    model_kind: "supplement".into(),
                    guard: Some("structured".into()),
                    confidence: Some(1.0),
                    ..Default::default()
                };
                let steps = Mutex::new(super::super::Steps::default());
                steve_i18n::with(locale, || {
                    k.core
                        .deliver_item_refs(
                            &task,
                            &lease,
                            text,
                            &[],
                            Some("me"),
                            &targets,
                            &[],
                            ThreadRouteRefSource::Structured,
                            &mut info,
                            &steps,
                            now(),
                        )
                        .unwrap();
                });
                k.db()
                    .messages(WS)
                    .unwrap()
                    .into_iter()
                    .last()
                    .unwrap()
                    .text
            };

            let short_reply = run_case(vec![active_id.clone()], "short follow-up");
            let long_text = "x".repeat(super::super::SUPPLEMENT_CARD_SUMMARY_CHARS + 20);
            let long_reply = run_case(vec![truncated_id.clone()], &long_text);
            let reopen_reply = run_case(vec![closed_id.clone()], "reopen note");
            let cancelled_reply = run_case(vec![cancel_id.clone()], "cancelled note");
            let closing_reply = run_case(vec![closing_id.clone()], "closing note");
            let multi_intro = steve_i18n::with(locale, || {
                steve_i18n::t!("core.thread.multi_task_offers", count = 2)
            });
            let reopen_links = k.db().store().links().from(WS, "item", &closed_id).unwrap();
            let reopen_reason = reopen_links
                .iter()
                .find(|l| l.predicate == "from" && l.object_id == closed_id)
                .and_then(|l| l.props.get("reason").and_then(Value::as_str))
                .unwrap_or_default()
                .to_string();

            if locale == steve_i18n::EN {
                for s in [
                    &short_reply,
                    &long_reply,
                    &reopen_reply,
                    &cancelled_reply,
                    &closing_reply,
                    &multi_intro,
                    &reopen_reason,
                ] {
                    assert!(
                        !has_han(s),
                        "B6 violation: unexpected Chinese text under EN locale: {s}"
                    );
                }
                assert!(short_reply.contains("Delivered as a supplement"));
                assert!(long_reply.contains("card shows summary"));
                assert!(reopen_reply.contains("Started a new cycle"));
                assert!(cancelled_reply.contains("is cancelled"));
                assert!(closing_reply.contains("is closing right now"));
                assert!(multi_intro.contains("Detected 2 distinct tasks"));
            } else {
                assert!(short_reply.contains("已作为补充送到"));
                assert!(long_reply.contains("卡片仅展示摘要"));
                assert!(reopen_reply.contains("开新一轮"));
                assert!(cancelled_reply.contains("已取消"));
                assert!(closing_reply.contains("正在结束"));
                assert!(multi_intro.contains("检测到 2 项独立任务"));
            }
        }
    }
}
