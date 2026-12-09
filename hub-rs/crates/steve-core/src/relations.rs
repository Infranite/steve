//! Typed item relationships (`blocks` prerequisites, symmetric `relates`, and directional `from`
//! origins): domain validation, single-write-transaction storage calls, blocking-gate integration,
//! localized timeline entries, and metrics.

use crate::error::{CoreError, Result};
use crate::lifecycle::deps_open;
use crate::{Core, Tx};
use serde_json::Value;
use steve_store::{AddBlocksOutcome, LinkUpsert, RetypeRelationOutcome};
use steve_types::{ItemRelation, ItemRelationDirection, ItemRelationKind, OfferRelation};

fn bounded_source(source: &str) -> &'static str {
    match source.trim() {
        "structured" => "structured",
        "model" => "model",
        _ => "manual",
    }
}

fn record_relation_metric(action: &'static str, kind: ItemRelationKind, source: &str) {
    metrics::counter!(
        "steve_item_relation_total",
        "action" => action,
        "kind" => kind.as_str(),
        "source" => bounded_source(source),
    )
    .increment(1);
}

impl Core {
    /// Lists all typed relations attached to `item_id` within `ws` (only `kind == "task"` items).
    pub fn item_relations(&self, ws: &str, item_id: &str) -> Result<Vec<ItemRelation>> {
        let item = self.tx().own_task(ws, item_id)?;
        Ok(self.store().item_relations().list(ws, &item.id)?)
    }

    /// Adds or updates a typed relation on `item_id` toward `target`.
    #[allow(clippy::too_many_arguments)]
    pub fn add_item_relation(
        &self,
        ws: &str,
        item_id: &str,
        target: &str,
        kind: ItemRelationKind,
        reason: &str,
        source: &str,
        actor: &str,
        extra_props: Option<Value>,
    ) -> Result<()> {
        let _ = self.tx().add_item_relation(
            ws,
            item_id,
            target,
            kind,
            reason,
            source,
            actor,
            extra_props,
        )?;
        Ok(())
    }

    /// Removes a typed relation from `item_id` toward `target` (or incoming `dependent -> item_id`).
    pub fn remove_item_relation(
        &self,
        ws: &str,
        item_id: &str,
        target: &str,
        kind: ItemRelationKind,
        direction: ItemRelationDirection,
        actor: &str,
    ) -> Result<()> {
        self.tx()
            .remove_item_relation(ws, item_id, target, kind, direction, actor)
    }

    /// Atomically converts an existing typed relation to `to_kind`, preserving reason and source unless overridden.
    #[allow(clippy::too_many_arguments)]
    pub fn retype_item_relation(
        &self,
        ws: &str,
        item_id: &str,
        target: &str,
        from_kind: ItemRelationKind,
        to_kind: ItemRelationKind,
        direction: ItemRelationDirection,
        reason_override: Option<&str>,
        actor: &str,
    ) -> Result<()> {
        self.tx().retype_item_relation(
            ws,
            item_id,
            target,
            from_kind,
            to_kind,
            direction,
            reason_override,
            actor,
        )
    }

    /// Applies structured/model typed relations onto a newly created or supplemented item,
    /// skipping self-links and relaxing cyclic `blocks` links to `relates` instead of failing.
    /// Returns only the relations whose underlying DB rows were newly inserted, with their effective `ItemRelationKind`.
    pub fn apply_item_relations(
        &self,
        ws: &str,
        item_id: &str,
        relations: &[(String, ItemRelationKind, String, String)],
        actor: &str,
    ) -> Vec<OfferRelation> {
        self.tx()
            .apply_item_relations(ws, item_id, relations, actor)
    }
}

impl Tx<'_> {
    /// Same as [`Core::apply_item_relations`], executed inside the caller's already-held `Tx`
    /// so relation writes and follow-up actions share one lock hold.
    pub(crate) fn apply_item_relations(
        &mut self,
        ws: &str,
        item_id: &str,
        relations: &[(String, ItemRelationKind, String, String)],
        actor: &str,
    ) -> Vec<OfferRelation> {
        let mut inserted = Vec::new();
        for (target, kind, reason, source) in relations {
            if target == item_id {
                continue;
            }
            let record = |effective_kind: ItemRelationKind| OfferRelation {
                item_id: target.clone().into(),
                kind: effective_kind,
                reason: (!reason.is_empty()).then(|| reason.clone()),
                source: (!source.is_empty()).then(|| source.clone()),
            };
            match self.add_item_relation(ws, item_id, target, *kind, reason, source, actor, None) {
                Ok(true) => inserted.push(record(*kind)),
                Ok(false) => {}
                Err(err)
                    if matches!(err, CoreError::DepCycle) && *kind == ItemRelationKind::Blocks =>
                {
                    tracing::warn!(
                        ws,
                        item = item_id,
                        target,
                        error = %err,
                        "blocking relation would cycle; relaxing to relates"
                    );
                    match self.add_item_relation(
                        ws,
                        item_id,
                        target,
                        ItemRelationKind::Relates,
                        reason,
                        source,
                        actor,
                        None,
                    ) {
                        Ok(true) => inserted.push(record(ItemRelationKind::Relates)),
                        Ok(false) => {}
                        Err(rel_err) => {
                            tracing::warn!(
                                ws,
                                item = item_id,
                                target,
                                error = %rel_err,
                                "failed to attach relaxed relates link"
                            );
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        ws,
                        item = item_id,
                        target,
                        kind = kind.as_str(),
                        error = %err,
                        "failed to attach item relation"
                    );
                }
            }
        }
        inserted
    }

    pub(crate) fn own_task(&self, ws: &str, id: &str) -> Result<crate::repo::Item> {
        let item = self.item(id)?;
        if item.workspace_id != ws || item.kind != "task" {
            return Err(CoreError::Status(
                404,
                steve_i18n::t!("core.item.not_found"),
            ));
        }
        Ok(item)
    }

    pub(crate) fn apply_block_side_effects(&mut self, item_id: &str) -> Result<()> {
        let db = self.db().clone();
        let i = self.item(item_id)?;
        if !deps_open(&db, item_id)?.is_empty() && i.phase.can_run() && !i.archived {
            crate::lifecycle::supersede_where(
                &db,
                item_id,
                |d| d.kind == "ask" || crate::lifecycle::stop_card(d),
                &steve_i18n::t!("core.relation.blocked_superseded"),
            )?;
            for s in db.sessions_of_item(item_id)? {
                if s.readonly == 0
                    && s.source == "Steve"
                    && let Some(turn) = self.rt().running(&s.id)
                {
                    self.st.cancels.push((turn, item_id.into()));
                }
            }
        }
        Ok(())
    }

    /// Attaches one typed routing relation and returns `true` only when a brand-new row was inserted
    /// (never when updating metadata on a pre-existing edge).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn add_item_relation(
        &mut self,
        ws: &str,
        item_id: &str,
        target: &str,
        kind: ItemRelationKind,
        reason: &str,
        source: &str,
        actor: &str,
        extra_props: Option<Value>,
    ) -> Result<bool> {
        let _ = self.own_task(ws, item_id)?;
        let _ = self.own_task(ws, target)?;
        let allows_self_reopen = kind == ItemRelationKind::From
            && extra_props
                .as_ref()
                .and_then(|v| v.get("new_cycle"))
                .is_some();
        if item_id == target && !allows_self_reopen {
            return Err(CoreError::Status(
                400,
                steve_i18n::t!("core.relation.self_forbidden"),
            ));
        }
        let db = self.db().clone();
        let source_clean = bounded_source(source);
        let inserted = match kind {
            ItemRelationKind::Blocks => {
                match db.item_relations().add_blocks_checked(
                    ws,
                    item_id,
                    target,
                    reason,
                    source_clean,
                )? {
                    AddBlocksOutcome::Cycle => return Err(CoreError::DepCycle),
                    AddBlocksOutcome::Added => {
                        db.timeline_add(
                            item_id,
                            actor,
                            "sys",
                            &steve_i18n::t!("core.relation.added_blocks", target = target),
                            None,
                        )?;
                        record_relation_metric("add", kind, source_clean);
                        self.apply_block_side_effects(item_id)?;
                        true
                    }
                    AddBlocksOutcome::MetaUpdated => {
                        record_relation_metric("add", kind, source_clean);
                        self.apply_block_side_effects(item_id)?;
                        false
                    }
                    AddBlocksOutcome::Unchanged => {
                        self.apply_block_side_effects(item_id)?;
                        false
                    }
                }
            }
            ItemRelationKind::Relates | ItemRelationKind::From => {
                let outcome = db.item_relations().upsert_link(
                    ws,
                    item_id,
                    target,
                    kind,
                    reason,
                    source_clean,
                    extra_props,
                )?;
                if outcome.is_changed() {
                    if !allows_self_reopen {
                        let msg = if kind == ItemRelationKind::Relates {
                            steve_i18n::t!("core.relation.added_relates", target = target)
                        } else {
                            steve_i18n::t!("core.relation.added_from", target = target)
                        };
                        db.timeline_add(item_id, actor, "sys", &msg, None)?;
                    }
                    record_relation_metric("add", kind, source_clean);
                }
                outcome == LinkUpsert::Inserted
            }
        };
        Ok(inserted)
    }

    pub(crate) fn remove_item_relation(
        &mut self,
        ws: &str,
        item_id: &str,
        target: &str,
        kind: ItemRelationKind,
        direction: ItemRelationDirection,
        actor: &str,
    ) -> Result<()> {
        if item_id == target {
            let msg_text = if kind == ItemRelationKind::From {
                steve_i18n::t!("core.relation.reopen_remove_forbidden")
            } else {
                steve_i18n::t!("core.relation.self_forbidden")
            };
            return Err(CoreError::Status(400, msg_text));
        }
        let _ = self.own_task(ws, item_id)?;
        let _ = self.own_task(ws, target)?;
        let (subject, object) = match direction {
            ItemRelationDirection::Outgoing => (item_id, target),
            ItemRelationDirection::Incoming => (target, item_id),
        };
        let db = self.db().clone();
        match kind {
            ItemRelationKind::Blocks => {
                if db.dep_remove(subject, object)? {
                    db.timeline_add(
                        subject,
                        actor,
                        "sys",
                        &steve_i18n::t!("core.relation.removed_blocks", target = object),
                        None,
                    )?;
                    self.check_blocked(subject)?;
                    record_relation_metric("remove", kind, "manual");
                }
            }
            ItemRelationKind::Relates => {
                if db.item_relations().remove_link(
                    ws,
                    subject,
                    object,
                    ItemRelationKind::Relates,
                )? {
                    db.timeline_add(
                        item_id,
                        actor,
                        "sys",
                        &steve_i18n::t!("core.relation.removed_relates", target = target),
                        None,
                    )?;
                    record_relation_metric("remove", kind, "manual");
                }
            }
            ItemRelationKind::From => {
                if db
                    .item_relations()
                    .remove_link(ws, subject, object, ItemRelationKind::From)?
                {
                    db.timeline_add(
                        subject,
                        actor,
                        "sys",
                        &steve_i18n::t!("core.relation.removed_from", target = object),
                        None,
                    )?;
                    record_relation_metric("remove", kind, "manual");
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn retype_item_relation(
        &mut self,
        ws: &str,
        item_id: &str,
        target: &str,
        from_kind: ItemRelationKind,
        to_kind: ItemRelationKind,
        direction: ItemRelationDirection,
        reason_override: Option<&str>,
        actor: &str,
    ) -> Result<()> {
        if item_id == target {
            let msg_text = if from_kind == ItemRelationKind::From {
                steve_i18n::t!("core.relation.reopen_retype_forbidden")
            } else {
                steve_i18n::t!("core.relation.self_forbidden")
            };
            return Err(CoreError::Status(400, msg_text));
        }
        let _ = self.own_task(ws, item_id)?;
        let _ = self.own_task(ws, target)?;

        let db = self.db().clone();
        match db.item_relations().retype(
            ws,
            item_id,
            target,
            from_kind,
            to_kind,
            direction,
            reason_override,
        )? {
            RetypeRelationOutcome::NotFound => Err(CoreError::Status(
                404,
                steve_i18n::t!("core.relation.not_found"),
            )),
            RetypeRelationOutcome::Cycle => Err(CoreError::DepCycle),
            RetypeRelationOutcome::Noop => Ok(()),
            RetypeRelationOutcome::Retyped {
                effective_source,
                unblocked_item,
                blocked_item,
                subject_item,
                object_item,
            } => {
                let target_id = object_item.as_str();
                let tl_msg = match to_kind {
                    ItemRelationKind::Blocks => {
                        steve_i18n::t!("core.relation.retyped_blocks", target = target_id)
                    }
                    ItemRelationKind::Relates => {
                        steve_i18n::t!("core.relation.retyped_relates", target = target_id)
                    }
                    ItemRelationKind::From => {
                        steve_i18n::t!("core.relation.retyped_from", target = target_id)
                    }
                };
                db.timeline_add(&subject_item, actor, "sys", &tl_msg, None)?;
                record_relation_metric("retype", to_kind, &effective_source);
                if let Some(blocked) = blocked_item {
                    self.apply_block_side_effects(&blocked)?;
                }
                if let Some(unblocked) = unblocked_item {
                    self.check_blocked(&unblocked)?;
                }
                Ok(())
            }
        }
    }
}
