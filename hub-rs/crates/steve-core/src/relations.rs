//! Typed item relationships (`blocks` prerequisites, symmetric `relates`, and directional `from`
//! origins): domain validation, blocking-gate integration, timeline recording, and metrics.

use crate::error::{CoreError, Result};
use crate::lifecycle::deps_open;
use crate::{Core, Tx};
use serde_json::Value;
use std::collections::HashSet;
use steve_types::{ItemRelation, ItemRelationDirection, ItemRelationKind};

fn bounded_source(source: &str) -> &'static str {
    match source {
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
    /// Lists all typed relations attached to `item_id` within `ws`.
    pub fn item_relations(&self, ws: &str, item_id: &str) -> Result<Vec<ItemRelation>> {
        let item = self.tx().own_item(ws, item_id)?;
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
        self.tx().add_item_relation(
            ws,
            item_id,
            target,
            kind,
            reason,
            source,
            actor,
            extra_props,
        )
    }

    /// Removes a typed relation from `item_id` toward `target` (or incoming dependent -> `item_id`).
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

    /// Converts an existing typed relation to `to_kind`, preserving reason & source unless overridden.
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
    /// skipping self-links and downgrading cyclic `blocks` links to `relates` instead of failing.
    pub(crate) fn apply_item_relations(
        &self,
        ws: &str,
        item_id: &str,
        relations: &[(String, ItemRelationKind, String, String)],
        actor: &str,
    ) {
        for (target, kind, reason, source) in relations {
            if target == item_id {
                continue;
            }
            if let Err(err) =
                self.add_item_relation(ws, item_id, target, *kind, reason, source, actor, None)
            {
                if *kind == ItemRelationKind::Blocks {
                    tracing::warn!(
                        ws,
                        item = item_id,
                        target,
                        error = %err,
                        "blocking relation would cycle; downgrading to relates"
                    );
                    if let Err(rel_err) = self.add_item_relation(
                        ws,
                        item_id,
                        target,
                        ItemRelationKind::Relates,
                        reason,
                        source,
                        actor,
                        None,
                    ) {
                        tracing::warn!(
                            ws,
                            item = item_id,
                            target,
                            error = %rel_err,
                            "failed to attach downgraded relates link"
                        );
                    }
                } else {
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
    }
}

impl Tx<'_> {
    pub(crate) fn own_item(&self, ws: &str, id: &str) -> Result<crate::repo::Item> {
        let item = self.item(id)?;
        if item.workspace_id != ws {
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
                "已设置前置事项，由 Hub 核对进度",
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
    ) -> Result<()> {
        let _ = self.own_item(ws, item_id)?;
        let _ = self.own_item(ws, target)?;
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
        match kind {
            ItemRelationKind::Blocks => {
                let already = db.deps_of(item_id)?.iter().any(|d| d == target);
                if !already && self.reaches(target, item_id, &mut HashSet::new())? {
                    return Err(CoreError::Status(
                        400,
                        steve_i18n::t!("core.item.dep_cycle"),
                    ));
                }
                let reason_clean = reason.trim();
                let source_clean = if source.trim().is_empty() {
                    "manual"
                } else {
                    source.trim()
                };
                let existing_empty_meta = db
                    .item_relations()
                    .link_meta(ws, item_id, target, ItemRelationKind::Blocks)?
                    .is_some_and(|(r, _)| !r.trim().is_empty());
                db.dep_add_with_meta(item_id, target, reason_clean, source_clean)?;
                if !already || (!reason_clean.is_empty() && !existing_empty_meta) {
                    if !already {
                        db.timeline_add(
                            item_id,
                            actor,
                            "sys",
                            &steve_i18n::t!("core.relation.added_blocks", target = target),
                            None,
                        )?;
                    }
                    record_relation_metric("add", kind, source_clean);
                }
                self.apply_block_side_effects(item_id)?;
            }
            ItemRelationKind::Relates => {
                let changed = db.item_relations().upsert_link(
                    ws,
                    item_id,
                    target,
                    ItemRelationKind::Relates,
                    reason,
                    source,
                    extra_props,
                )?;
                if changed {
                    db.timeline_add(
                        item_id,
                        actor,
                        "sys",
                        &steve_i18n::t!("core.relation.added_relates", target = target),
                        None,
                    )?;
                    record_relation_metric("add", kind, source);
                }
            }
            ItemRelationKind::From => {
                let changed = db.item_relations().upsert_link(
                    ws,
                    item_id,
                    target,
                    ItemRelationKind::From,
                    reason,
                    source,
                    extra_props,
                )?;
                if changed {
                    db.timeline_add(
                        item_id,
                        actor,
                        "sys",
                        &steve_i18n::t!("core.relation.added_from", target = target),
                        None,
                    )?;
                    record_relation_metric("add", kind, source);
                }
            }
        }
        Ok(())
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
        let _ = self.own_item(ws, item_id)?;
        let _ = self.own_item(ws, target)?;
        let (subject, object) = match direction {
            ItemRelationDirection::Outgoing => (item_id, target),
            ItemRelationDirection::Incoming => (target, item_id),
        };
        let db = self.db().clone();
        match kind {
            ItemRelationKind::Blocks => {
                db.dep_remove(subject, object)?;
                db.timeline_add(
                    subject,
                    actor,
                    "sys",
                    &steve_i18n::t!("core.relation.removed_blocks", target = object),
                    None,
                )?;
                self.check_blocked(subject)?;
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
                }
            }
        }
        record_relation_metric("remove", kind, "manual");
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
        let _ = self.own_item(ws, item_id)?;
        let _ = self.own_item(ws, target)?;
        if from_kind == to_kind
            && direction == ItemRelationDirection::Outgoing
            && reason_override.is_none()
        {
            return Ok(());
        }

        let (old_subj, old_obj) = match direction {
            ItemRelationDirection::Outgoing => (item_id, target),
            ItemRelationDirection::Incoming => (target, item_id),
        };
        let db = self.db().clone();
        let (existing_reason, existing_source) = db
            .item_relations()
            .link_meta(ws, old_subj, old_obj, from_kind)?
            .unwrap_or_else(|| (String::new(), "manual".to_string()));
        let effective_reason = reason_override
            .map(str::trim)
            .unwrap_or(existing_reason.trim())
            .to_string();

        // Validate DAG cycle BEFORE mutating existing state so a rejected retype leaves the link intact.
        if to_kind == ItemRelationKind::Blocks {
            let already = db.deps_of(item_id)?.iter().any(|d| d == target);
            if !already && self.reaches(target, item_id, &mut HashSet::new())? {
                return Err(CoreError::Status(
                    400,
                    steve_i18n::t!("core.item.dep_cycle"),
                ));
            }
        }

        match from_kind {
            ItemRelationKind::Blocks => {
                db.dep_remove(old_subj, old_obj)?;
                self.check_blocked(old_subj)?;
            }
            ItemRelationKind::Relates | ItemRelationKind::From => {
                db.item_relations()
                    .remove_link(ws, old_subj, old_obj, from_kind)?;
            }
        }

        match to_kind {
            ItemRelationKind::Blocks => {
                db.dep_add_with_meta(item_id, target, &effective_reason, &existing_source)?;
                self.apply_block_side_effects(item_id)?;
            }
            ItemRelationKind::Relates | ItemRelationKind::From => {
                db.item_relations().upsert_link(
                    ws,
                    item_id,
                    target,
                    to_kind,
                    &effective_reason,
                    &existing_source,
                    None,
                )?;
            }
        }
        db.timeline_add(
            item_id,
            actor,
            "sys",
            &steve_i18n::t!(
                "core.relation.retyped",
                target = target,
                kind = to_kind.as_str()
            ),
            None,
        )?;
        record_relation_metric("retype", to_kind, &existing_source);
        Ok(())
    }
}
