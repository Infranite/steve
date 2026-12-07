//! Internal typed relation helpers used during PR 1 routing/supplement/offer delivery.
//! Full CRUD HTTP/Core APIs and retype transactions land in PR 3.

use crate::Core;
use crate::Tx;
use crate::error::{CoreError, Result};
use crate::lifecycle::deps_open;
use serde_json::Value;
use steve_types::ItemRelationKind;

impl Core {
    /// Applies structured/model typed relations onto a newly created or supplemented item,
    /// skipping self-links and downgrading cyclic `blocks` links to `relates` instead of failing. bridge-guard-exception: graph edge relaxation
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
            if let Err(err) = self
                .tx()
                .attach_routing_relation(ws, item_id, target, *kind, reason, source, None)
            {
                if *kind == ItemRelationKind::Blocks {
                    tracing::warn!(
                        ws,
                        item = item_id,
                        target,
                        error = %err,
                        "blocking relation would cycle; downgrading to relates" // bridge-guard-exception: graph edge relaxation
                    );
                    if let Err(rel_err) = self.tx().attach_routing_relation(
                        ws,
                        item_id,
                        target,
                        ItemRelationKind::Relates,
                        reason,
                        source,
                        None,
                    ) {
                        tracing::warn!(
                            ws,
                            item = item_id,
                            target,
                            error = %rel_err,
                            "failed to attach downgraded relates link" // bridge-guard-exception: graph edge relaxation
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
            let _ = actor;
        }
    }
}

impl Tx<'_> {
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

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn attach_routing_relation(
        &mut self,
        ws: &str,
        item_id: &str,
        target: &str,
        kind: ItemRelationKind,
        reason: &str,
        source: &str,
        extra_props: Option<Value>,
    ) -> Result<()> {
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
                steve_i18n::t!("core.error.invalid", fields = "refs"),
            ));
        }
        let db = self.db().clone();
        let source_clean = match source.trim() {
            "structured" => "structured",
            "model" => "model",
            _ => "manual",
        };
        match kind {
            ItemRelationKind::Blocks => {
                match db.dep_add_checked_with_meta(item_id, target, reason.trim(), source_clean) {
                    Ok(_) => self.apply_block_side_effects(item_id)?,
                    Err(crate::error::CoreError::Store(steve_store::StoreError::Rejected(
                        ref msg_str,
                    ))) if msg_str == "dep_cycle" => {
                        return Err(CoreError::Status(
                            400,
                            steve_i18n::t!("core.item.dep_cycle"),
                        ));
                    }
                    Err(e) => return Err(e),
                }
            }
            ItemRelationKind::Relates | ItemRelationKind::From => {
                db.item_relations().upsert_link(
                    ws,
                    item_id,
                    target,
                    kind,
                    reason,
                    source_clean,
                    extra_props,
                )?;
            }
        }
        Ok(())
    }
}
