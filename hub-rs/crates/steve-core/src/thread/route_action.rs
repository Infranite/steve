//! Deterministic item-state routing delivery (`deliver_item_refs`) and user card actions
//! (`POST /api/thread/:id/route-action`: undo cycle reopen, reopen cancelled item, or fork new).

use super::handle::RouteInfo;
use super::offer::{ThreadItem, not_found};
use super::{Steps, lock, record_route_metric, record_route_override, stamp_route_step};
use crate::Core;
use crate::cycle::{CLOSED, CLOSING};
use crate::error::{CoreError, Result};
use crate::repo::FileRef;
use crate::util::{js_head, now};
use serde_json::{Map, Value, json};
use std::sync::Mutex;
use steve_store::{ReceiptDispatch, ThreadTask, thread};
use steve_types::{
    CloseKind, ItemRelationKind, ThreadCancelledChoice, ThreadCancelledRoute, ThreadCycleReopen,
    ThreadCycleReopenState, ThreadRouteAction, ThreadRouteDelivery, ThreadRouteRefSource,
    ThreadSupplementSummary,
};

impl Core {
    /// Deterministically delivers a conversation supplement/reference to one or more verified
    /// workspace items according to each item's current lifecycle state:
    /// - Open (`Ready | Active | Paused | Closing(Complete)`): append verbatim to current cycle.
    /// - Closed (`completed` / `failed`): start a new cycle with verbatim text + undoable card + `From` link.
    /// - Cancelled (`closed(cancelled)` / `closing(cancel)`): emit prompt card (`重新打开` / `新建事项`).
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

        if task.space == super::MAIN {
            self.phase(ws, "supplement");
        }
        let step_idx = Steps::begin(
            steps,
            "supplement",
            json!({
                "items": unique_targets,
                "ref_source": ref_source,
                "files": files.len(),
            }),
        );

        let (summary, truncated) = super::make_card_summary(text);
        let mut supplement_summaries: Vec<ThreadSupplementSummary> = Vec::new();
        let mut cycle_reopens: Vec<ThreadCycleReopen> = Vec::new();
        let mut cancelled_routes: Vec<ThreadCancelledRoute> = Vec::new();
        let mut ack_lines: Vec<String> = Vec::new();
        let mut first_disp: Option<(String, String)> = None;
        let mut primary_delivery: Option<ThreadRouteDelivery> = None;
        let single_target = unique_targets.len() == 1;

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

            let slot = if single_target {
                String::new()
            } else {
                format!("ref:{id}")
            };

            let is_fail_closing = item.phase == CLOSING
                && item
                    .closing
                    .as_ref()
                    .is_some_and(|c| c.kind == CloseKind::Fail);
            if is_fail_closing {
                ack_lines.push(format!(
                    "{}「{}」正在结束本轮，请稍候再试。",
                    item.id, item.title
                ));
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
                    item_id: item.id.clone().into(),
                    item_title: item.title.clone(),
                    origin_message_id: mid.to_string(),
                    summary: summary.clone(),
                    truncated,
                    state: ThreadCancelledChoice::Open,
                    result_item_id: None,
                });
                ack_lines.push(format!(
                    "{}「{}」已取消：要重新打开并补充，还是基于此新建事项？",
                    item.id, item.title
                ));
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

                let reopened = self.tx().start_new_cycle(id, actor, None)?;
                let _ = self.tx().ensure_cwd(id);
                let disp_id = self.forward_slot(id, text, files, mid, &slot)?;

                let reopen_reason = steve_i18n::t!(
                    "core.relation.reopen_from_cycle",
                    prev = prev_cycle,
                    next = reopened.cycle
                );
                self.add_item_relation(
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
                self.apply_item_relations(ws, id, extra_relations, actor);

                cycle_reopens.push(ThreadCycleReopen {
                    item_id: id.clone().into(),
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
                });
                ack_lines.push(format!(
                    "已为 {id} 开新一轮（第 {} 轮），并附上补充内容。",
                    reopened.cycle
                ));
                if first_disp.is_none() {
                    first_disp = Some((id.clone(), disp_id));
                }
                record_route_metric(ref_source, ThreadRouteDelivery::SupplementNewCycle);
                primary_delivery.get_or_insert(ThreadRouteDelivery::SupplementNewCycle);
            } else {
                let disp_id = self.forward_slot(id, text, files, mid, &slot)?;
                self.apply_item_relations(ws, id, extra_relations, actor);
                supplement_summaries.push(ThreadSupplementSummary {
                    item_id: id.clone().into(),
                    item_title: item.title.clone(),
                    summary: summary.clone(),
                    truncated,
                });
                ack_lines.push(format!("已作为补充送到 {id}。"));
                if first_disp.is_none() {
                    first_disp = Some((id.clone(), disp_id));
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
                "signals": ["explicit"],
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

    /// Handles card actions from conversation routing cards (`POST /api/thread/:id/route-action`).
    pub fn thread_route_action(
        &self,
        ws: &str,
        msg_id: &str,
        item_id: &str,
        action: ThreadRouteAction,
        by: Option<&str>,
    ) -> Result<Value> {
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
                        CoreError::Status(400, "这条回复里没有可撤销的开新一轮记录".into())
                    })?;
                if reopens[pos].state == ThreadCycleReopenState::Undone {
                    return Err(CoreError::Status(409, "already".into()));
                }
                let reopen = reopens[pos].clone();
                let origin_mid = msg
                    .meta
                    .get("origin")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| msg.id.clone());

                let item = self.tx().own_item(ws, item_id)?;
                if item.cycle != reopen.new_cycle {
                    return Err(CoreError::Status(
                        409,
                        "事项已经继续进入后续轮次，不能再直接撤销自动开新一轮".into(),
                    ));
                }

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
                self.tx().undo_cycle_reopen_in(
                    ws,
                    item_id,
                    &lw,
                    reopen.prev_archived,
                    reopen.new_cycle,
                    &origin_mid,
                    actor,
                )?;

                reopens[pos].state = ThreadCycleReopenState::Undone;
                self.store()
                    .message_patch_meta(&msg.id, &json!({ "cycle_reopens": reopens }))?;
                self.said(ws, &msg.space, &msg.id);
                record_route_override("undo_reopen");
                Ok(json!({ "ok": true, "item_id": item_id, "state": "undone" }))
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
                        CoreError::Status(400, "这条回复里没有对应的已取消事项卡片".into())
                    })?;
                if routes[pos].state != ThreadCancelledChoice::Open {
                    return Err(CoreError::Status(409, "already".into()));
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

                let item = self.tx().own_item(ws, item_id)?;
                let prev_cycle = item.cycle;
                let reopened = if item.phase == CLOSED {
                    self.tx().start_new_cycle(item_id, actor, None)?
                } else {
                    item
                };
                let _ = self.tx().ensure_cwd(item_id);
                let _disp_id = self.forward_slot(
                    item_id,
                    &om.text,
                    &files,
                    &om.id,
                    &format!("cancelled_reopen:{item_id}"),
                )?;
                if reopened.cycle > prev_cycle {
                    let reopen_reason = steve_i18n::t!(
                        "core.relation.reopen_from_cycle",
                        prev = prev_cycle,
                        next = reopened.cycle
                    );
                    self.add_item_relation(
                        ws,
                        item_id,
                        item_id,
                        ItemRelationKind::From,
                        &reopen_reason,
                        "structured",
                        actor,
                        Some(json!({
                            "prev_cycle": prev_cycle,
                            "new_cycle": reopened.cycle,
                            "origin_message_id": om.id,
                        })),
                    )?;
                }

                routes[pos].state = ThreadCancelledChoice::Reopened;
                self.store()
                    .message_patch_meta(&msg.id, &json!({ "cancelled_routes": routes }))?;
                self.said(ws, &msg.space, &msg.id);
                record_route_override("cancelled_reopen");
                Ok(json!({ "ok": true, "item_id": item_id, "state": "reopened" }))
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
                        CoreError::Status(400, "这条回复里没有对应的已取消事项卡片".into())
                    })?;
                if routes[pos].state != ThreadCancelledChoice::Open {
                    return Err(CoreError::Status(409, "already".into()));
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
                let project = self.store().item(item_id)?.and_then(|i| i.project_id);

                let slot = format!("cancelled_new:{item_id}");
                let (new_item, _already, _disp_id) = self.thread_item_once_slot(ThreadItem {
                    ws,
                    origin: &om.id,
                    dispatch_slot: &slot,
                    title: js_head(&om.text, 24).to_string(),
                    goal: om.text.clone(),
                    bot: None,
                    node: None,
                    node_tags: Vec::new(),
                    placement_reason: None,
                    placement_why: None,
                    project,
                    tags: Vec::new(),
                    deps: Vec::new(),
                    files,
                    from_question: false,
                    answer: None,
                    start: true,
                    by: by.map(str::to_owned),
                })?;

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

                routes[pos].state = ThreadCancelledChoice::CreatedNew;
                routes[pos].result_item_id = Some(new_item.id.clone().into());
                self.store()
                    .message_patch_meta(&msg.id, &json!({ "cancelled_routes": routes }))?;
                self.said(ws, &msg.space, &msg.id);
                record_route_override("cancelled_create_new");
                Ok(json!({
                    "ok": true,
                    "item_id": item_id,
                    "result_item_id": new_item.id,
                    "state": "created_new"
                }))
            }
        }
    }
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
        actor: &str,
    ) -> Result<()> {
        let db = self.db().clone();
        db.store().write(|w| {
            steve_store::lifecycle_write_in(w, item_id, lw)?;
            if prev_archived {
                steve_store::item_set_archived_in(w, item_id, true)?;
            }
            let ts = now();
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
            Ok::<_, steve_store::StoreError>(())
        })?;
        for s in db.sessions_of_item(item_id)? {
            if s.status != "ended" && s.cycle >= new_cycle {
                self.end_and_release(&s.id)?;
            }
        }
        db.item_relations()
            .remove_cycle_reopen_from(ws, item_id, new_cycle)?;
        db.timeline_add(
            item_id,
            actor,
            "sys",
            "撤销自动开新轮，恢复已关闭状态",
            None,
        )?;
        Ok(())
    }
}
