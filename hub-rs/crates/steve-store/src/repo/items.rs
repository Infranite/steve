//! Items with their goals, dependencies, timeline and artifacts.

use serde_json::{Map, Value};
use steve_types::{ItemPhase, ItemRelation, ItemRelationDirection, ItemRelationKind, Millis};

use super::Cached;
use rusqlite::params;
use serde::{Deserialize, Serialize};

use super::{Sets, all, file_refs, must, next_counter, one, revision, to_json};
use crate::types::{double, json_or};
use crate::{
    Artifact, FileRef, Goal, Item, Parent, PlanRound, PlanStep, Result, Snooze, Store, StoreError,
    TimelineEntry, Workspace, now, uid,
};

impl Store {
    pub fn items(&self) -> Items<'_> {
        Items(self)
    }
    pub fn deps(&self) -> Deps<'_> {
        Deps(self)
    }
    pub fn item_relations(&self) -> ItemRelations<'_> {
        ItemRelations(self)
    }
    pub fn timeline(&self) -> Timeline<'_> {
        Timeline(self)
    }
    pub fn artifacts(&self) -> Artifacts<'_> {
        Artifacts(self)
    }
}

/// Fields supplied when creating an item.
/// Intentionally omits [`Default`] so every caller must supply an explicit [`steve_types::ItemOrigin`].
#[derive(Debug, Clone, Deserialize)]
pub struct NewItem {
    pub title: String,
    pub goal: String,
    /// An empty ID leaves the item unassigned (it has not passed placement yet).
    pub bot_id: String,
    pub project_id: Option<String>,
    pub kind: Option<String>,
    pub phase: Option<ItemPhase>,
    pub source: Option<(String, steve_types::ItemSourceKind)>,
    pub parent: Option<Parent>,
    /// Written in the same transaction; for a task item they may hold at most one category
    /// ([`super::kinds::checked`]); ambiguous multiple categories are refused.
    #[serde(default)]
    pub tags: Vec<String>,
    /// The member who asked for it (`items.requested_by`): whose access its runs use. `None`: Steve,
    /// a flow, a schedule (the workspace's service principal).
    #[serde(default)]
    pub requested_by: Option<String>,
    /// True when `title` is a deterministic fallback and should be highlighted for renaming (#671).
    #[serde(default)]
    pub title_fallback: bool,
    /// Required typed origin (`requested`, approved `inferred`, or `derived`).
    pub origin: steve_types::ItemOrigin,
}

/// Editable item metadata. Cycle changes use the lifecycle repository.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct ItemPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<Vec<PlanStep>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub cwd: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub branch: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub accept_mode: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub bot_id: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub project_id: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub star: Option<bool>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub due: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub snooze: Option<Option<Snooze>>,
    /// Explicitly update or clear the fallback-title flag (`Some(false)` is also implied by `title`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_fallback: Option<bool>,
}

pub struct Items<'a>(&'a Store);

const ITEM: &str = "SELECT * FROM items WHERE id = ?";

impl Items<'_> {
    /// Open items whose active execution may have left a delivery or question receipt.
    pub fn working_ids(&self) -> Result<Vec<String>> {
        self.0.read_conn(|c| all(
            c,
            "SELECT id FROM items WHERE kind='task' AND phase IN ('active','closing') AND archived=0 ORDER BY rowid",
            [],
            |r| r.get(0),
        ))
    }

    /// Direct descendants only, including archived/failed attempts. Parent links are scoped to
    /// the same workspace, including for old data that predates validation of those links.
    pub fn children(&self, parent: &str) -> Result<Vec<Item>> {
        self.0.read_conn(|c| {
            all(
                c,
                "SELECT i.* FROM items i JOIN items p ON p.id=? AND p.workspace_id=i.workspace_id
                 WHERE i.kind='task' AND json_extract(i.parent,'$.item')=p.id AND i.id<>p.id",
                [parent],
                Item::from_row,
            )
        })
    }

    /// Replayed after boot as well as on the lifecycle tick. The archive flag of the parent is
    /// irrelevant: closing it retired its unfinished descendants even if it was later archived.
    pub fn closed_parents(&self) -> Result<Vec<String>> {
        self.0.read_conn(|c| {
            all(c,
                "SELECT p.id FROM items p WHERE p.phase='closed' AND p.outcome IN ('completed','cancelled')
                 AND EXISTS(SELECT 1 FROM items i WHERE i.workspace_id=p.workspace_id
                     AND json_extract(i.parent,'$.item')=p.id AND i.id<>p.id)",
                [], |r| r.get(0))
        })
    }

    /// Task items (not chats), archived or not, most recently updated first.
    pub fn list(&self, ws: &str, archived: bool) -> Result<Vec<Item>> {
        self.0.read_conn(|c| {
            all(
                c,
                "SELECT * FROM items WHERE workspace_id = ? AND kind = 'task' AND archived = ? ORDER BY updated DESC",
                params![ws, archived as i64],
                Item::from_row,
            )
        })
    }

    /// Every task item of the workspace, archived included.
    pub fn all(&self, ws: &str) -> Result<Vec<Item>> {
        self.0.read_conn(|c| all(c, "SELECT * FROM items WHERE workspace_id = ? AND kind = 'task' ORDER BY updated DESC", [ws], Item::from_row))
    }

    pub fn get(&self, id: &str) -> Result<Option<Item>> {
        self.0.read_conn(|c| one(c, ITEM, [id], Item::from_row))
    }

    /// Task ids are `<item_prefix>-<n>` from the global `item:<prefix>` counter; chats get `chat_…` and no 0.
    /// Goal version 1 is written with it.
    pub fn create(&self, ws: &str, p: &NewItem) -> Result<Option<Item>> {
        self.0.write_conn(|w| {
            let transaction = w.tx()?;
            let mut emitted = Vec::new();
            let item = create_on(
                self.0,
                transaction.connection(),
                &mut |e| emitted.push(e),
                ws,
                p,
            )?;
            transaction.commit()?;
            for event in emitted {
                w.publish(event);
            }
            Ok(Some(item))
        })
    }

    /// Creates an item inside an existing storage-contract transaction [`crate::W`].
    pub fn create_in(w: &mut crate::W<'_>, ws: &str, p: &NewItem) -> Result<Item> {
        w.scope(|w| {
            let mut emitted = Vec::new();
            let item = create_on(w.store, w.conn, &mut |e| emitted.push(e), ws, p)?;
            for event in emitted {
                w.emit(event);
            }
            Ok(item)
        })
    }
}

fn validate_origin(
    conn: &rusqlite::Connection,
    ws: &str,
    origin: &steve_types::ItemOrigin,
) -> Result<(&'static str, Option<String>, Option<String>)> {
    use steve_types::{InferredApproval, ItemOrigin, RequestedBy};
    match origin {
        ItemOrigin::Requested { by } => {
            let valid = match by {
                RequestedBy::Member { id } => !id.trim().is_empty(),
                RequestedBy::Schedule { flow_id } => !flow_id.trim().is_empty(),
                RequestedBy::Automation { source } => !source.trim().is_empty(),
            };
            if !valid {
                return Err(StoreError::Rejected(
                    "requested item origin requires a non-empty actor".into(),
                ));
            }
            Ok((origin.code(), None, None))
        }
        ItemOrigin::Derived { parent } => {
            if parent.trim().is_empty() {
                return Err(StoreError::Rejected(
                    "derived item origin requires a non-empty parent".into(),
                ));
            }
            Ok((origin.code(), None, None))
        }
        ItemOrigin::Inferred { approval } => match approval {
            InferredApproval::Proposal { proposal_id } => {
                if proposal_id.trim().is_empty() {
                    return Err(StoreError::Rejected(
                        "inferred proposal item requires non-empty proposal_id".into(),
                    ));
                }
                let exists = super::exists(
                    conn,
                    "SELECT 1 FROM item_proposals WHERE id = ? AND workspace_id = ? AND status = 'open'",
                    [proposal_id.as_str(), ws],
                )?;
                if !exists {
                    return Err(StoreError::Rejected(format!(
                        "inferred item proposal {proposal_id} does not exist in workspace {ws}"
                    )));
                }
                Ok((origin.code(), Some(proposal_id.clone()), None))
            }
            InferredApproval::SourceDirect {
                source_ref,
                authorized_by,
            } => {
                if authorized_by.trim().is_empty() {
                    return Err(StoreError::Rejected(
                        "source-direct inferred item requires non-empty authorized_by".into(),
                    ));
                }
                Ok((origin.code(), None, Some(to_json(source_ref)?)))
            }
        },
    }
}

fn create_on(
    store: &Store,
    conn: &rusqlite::Connection,
    emit: &mut impl FnMut(steve_types::BusEvent),
    ws: &str,
    p: &NewItem,
) -> Result<Item> {
    let (origin_code, proposal_id, origin_source_ref) = validate_origin(conn, ws, &p.origin)?;
    let kind = p.kind.as_deref().unwrap_or("task");
    let prefix = one(
        conn,
        "SELECT * FROM workspaces WHERE id = ?",
        [ws],
        Workspace::from_row,
    )?
    .map(|w| w.item_prefix)
    .unwrap_or_else(|| "ST".into());
    let task = kind == "task";
    /* checked before anything is written: a refused set leaves no item behind */
    let tags = if task {
        super::kinds::ensure_on(conn, emit, ws)?;
        super::kinds::checked(conn, ws, &p.tags)?
    } else {
        p.tags.clone()
    };
    let no = if task {
        next_counter(conn, &format!("item:{prefix}"))?
    } else {
        0
    };
    let id = if task {
        format!("{prefix}-{no}")
    } else {
        uid("chat")
    };
    let t = now();
    let source = match &p.source {
        Some((label, kind)) => {
            if !kind.is_creatable() {
                return Err(crate::ItemSourceError::RetiredKind {
                    code: kind.as_str().to_owned(),
                }
                .into());
            }
            to_json(&(label, kind))?
        }
        None => to_json(&("对话", steve_types::ItemSourceKind::Chat))?,
    };
    let parent = p.parent.as_ref().map(to_json).transpose()?;
    conn.run(
        "INSERT INTO items (id, workspace_id, no, kind, title, phase, bot_id, project_id, priority, source, parent, created, updated, requested_by, title_fallback, origin, proposal_id, origin_source_ref) VALUES (?, ?, ?, ?, ?, ?, NULLIF(?, ''), ?, 'medium', ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            id,
            ws,
            no,
            kind,
            p.title,
            p.phase.unwrap_or_default().as_str(),
            p.bot_id,
            p.project_id,
            source,
            parent,
            t,
            t,
            p.requested_by,
            p.title_fallback,
            origin_code,
            proposal_id,
            origin_source_ref
        ],
    )?;
    super::put_item_tags(conn, &id, &tags)?;
    conn.run(
        "INSERT INTO item_goals (item_id, version, text, created) VALUES (?, 1, ?, ?)",
        params![id, p.goal, t],
    )?;
    if task {
        // stats: the item's first status
        mark_phase_change(conn, ws, &id, t, None, p.phase.unwrap_or_default().as_str())?;
    }
    if let Some(until) = crate::diagnostics::capture_created(conn, ws, &id, t) {
        store.stage_diagnostic_until(until);
    }
    emit(
        steve_types::DomainEvent::from(steve_types::WorkEvent::Item {
            ws: ws.into(),
            id: id.clone().into(),
        })
        .into(),
    );
    must(one(conn, ITEM, [&id], Item::from_row)?)
}

impl Items<'_> {
    /// Sets the given fields and `updated`; an empty patch changes nothing and publishes nothing.
    pub fn patch(&self, id: &str, p: &ItemPatch) -> Result<Option<Item>> {
        self.0.write_conn(|w| {
            // stats: a status change leaves exactly one mark, in the same transaction as the change
            let transaction = w.tx()?;
            let tx = transaction.connection();
            let changed = patch_on(tx, id, p)?;
            transaction.commit()?;
            if changed {
                if let Some(ws) = crate::repo::one(
                    w.c,
                    "SELECT workspace_id FROM items WHERE id = ?",
                    [id],
                    |r| r.get::<_, String>(0),
                )? {
                    w.publish(steve_types::DomainEvent::from(
                        steve_types::WorkEvent::Item {
                            ws: ws.into(),
                            id: id.into(),
                        },
                    ));
                }
            }
            one(w.c, ITEM, [id], Item::from_row)
        })
    }

    /// Switches the item's design gate. Kept out of [`ItemPatch`] on purpose: no general item write
    /// (an agent's update, a module, a stored undo) can turn it, only the owner's own request. `None`
    /// when there is no such item; an unchanged value bumps and publishes nothing.
    pub fn set_design_gate(&self, id: &str, on: bool) -> Result<Option<Item>> {
        self.0.write_conn(|w| {
            let n = w.c.run(
                "UPDATE items SET design_gate = ?, updated = ? WHERE id = ? AND design_gate != ?",
                params![on as i64, now(), id, on as i64],
            )?;
            if n > 0 {
                if let Some(ws) = crate::repo::one(
                    w.c,
                    "SELECT workspace_id FROM items WHERE id = ?",
                    [id],
                    |r| r.get::<_, String>(0),
                )? {
                    w.publish(steve_types::DomainEvent::from(
                        steve_types::WorkEvent::Item {
                            ws: ws.into(),
                            id: id.into(),
                        },
                    ));
                }
            }
            one(w.c, ITEM, [id], Item::from_row)
        })
    }

    /// Deletes the item and what hangs off it; sessions and decisions are kept but unlinked.
    pub fn remove(&self, id: &str) -> Result<()> {
        use crate::contract::Q;
        use sea_query::{Expr, ExprTrait, Query};

        self.0.write(|w| {
            let item = || Expr::col("item_id").eq(id);
            w.exec(
                Query::update()
                    .table("sessions")
                    .value("item_id", None::<String>)
                    .value("no", 0_i64)
                    .and_where(item()),
            )?;
            let artifacts = Query::select()
                .column("id")
                .from("artifacts")
                .and_where(item())
                .take();
            w.exec(
                Query::delete()
                    .from_table("artifact_roles")
                    .and_where(Expr::col("artifact_id").in_subquery(artifacts)),
            )?;
            for table in [
                "item_tags",
                "item_goals",
                "timeline",
                "annotations",
                "artifacts",
                "thread_forwarded",
            ] {
                w.exec(Query::delete().from_table(table).and_where(item()))?;
            }
            w.exec(
                Query::delete()
                    .from_table("thread_dispatch_refs")
                    .and_where(Expr::col("target_item_id").eq(id)),
            )?;
            let ws: Option<String> = w.one(
                Query::select()
                    .column("workspace_id")
                    .from("items")
                    .and_where(Expr::col("id").eq(id)),
                |row| row.get(0),
            )?;
            if let Some(ref ws_id) = ws {
                w.exec(
                    Query::delete()
                        .from_table("links")
                        .and_where(Expr::col("workspace_id").eq(ws_id.as_str()))
                        .and_where(Expr::col("subject_type").eq("item"))
                        .and_where(Expr::col("subject_id").eq(id)),
                )?;
                w.exec(
                    Query::delete()
                        .from_table("links")
                        .and_where(Expr::col("workspace_id").eq(ws_id.as_str()))
                        .and_where(Expr::col("object_type").eq("item"))
                        .and_where(Expr::col("object_id").eq(id)),
                )?;
            }
            w.exec(
                Query::delete()
                    .from_table("item_deps")
                    .and_where(item().or(Expr::col("dep_id").eq(id))),
            )?;
            w.exec(
                Query::update()
                    .table("decisions")
                    .value("item_id", None::<String>)
                    .and_where(item()),
            )?;
            w.exec(
                Query::delete()
                    .from_table("items")
                    .and_where(Expr::col("id").eq(id)),
            )?;
            if let Some(ws) = ws {
                w.emit(steve_types::DomainEvent::from(
                    steve_types::WorkEvent::Item {
                        ws: ws.clone().into(),
                        id: id.into(),
                    },
                ));
                if let Some(hook) = self.0.item_deleted_hook() {
                    hook(w, &ws, id).map_err(crate::StoreError::Hook)?;
                }
            }
            Ok(())
        })
    }

    /// Goal history, oldest first.
    pub fn goals(&self, id: &str) -> Result<Vec<Goal>> {
        self.0.read_conn(|c| {
            all(
                c,
                "SELECT version, text, created FROM item_goals WHERE item_id = ? ORDER BY version",
                [id],
                |r| {
                    Ok(Goal {
                        version: r.get(0)?,
                        text: r.get(1)?,
                        created: r.get(2)?,
                    })
                },
            )
        })
    }

    /// The current goal text ("" if none).
    pub fn goal(&self, id: &str) -> Result<String> {
        self.0.read_conn(|c| {
            Ok(one(
                c,
                "SELECT text FROM item_goals WHERE item_id = ? ORDER BY version DESC LIMIT 1",
                [id],
                |r| r.get(0),
            )?
            .unwrap_or_default())
        })
    }

    /// Earlier plans, oldest first.
    pub fn plan_rounds(&self, id: &str) -> Result<Vec<PlanRound>> {
        self.0.read_conn(|c| {
            all(
                c,
                "SELECT version, patch, created FROM revisions WHERE object_type = 'item_plan' AND object_id = ? ORDER BY version",
                [id],
                |r| {
                    let v: serde_json::Value = json_or(r.get(1)?, serde_json::Value::Null);
                    Ok(PlanRound {
                        round: r.get(0)?,
                        steps: serde_json::from_value(v["steps"].clone()).unwrap_or_default(),
                        end: v["end"].as_str().unwrap_or("replaced").to_string(),
                        created: r.get(2)?,
                    })
                },
            )
        })
    }

    /// Keeps a plan that is being replaced (`end`: `replaced` or `done`); returns its round number.
    pub fn add_plan_round(
        &self,
        ws: &str,
        id: &str,
        steps: &[PlanStep],
        end: &str,
        author: &str,
    ) -> Result<i64> {
        self.0.write_conn(|w| {
            let last: Option<i64> = one(
                w.c,
                "SELECT MAX(version) FROM revisions WHERE object_type = 'item_plan' AND object_id = ?",
                [id],
                |r| r.get(0),
            )?
            .flatten();
            let v = last.unwrap_or(0) + 1;
            revision(w.c, ws, "item_plan", id, v, &serde_json::json!({ "steps": steps, "end": end }), author)?;
            w.publish(steve_types::DomainEvent::from(
                steve_types::WorkEvent::Item {
                    ws: ws.into(),
                    id: id.into(),
                },
            ));
            Ok(v)
        })
    }

    /// Appends a goal version; returns it.
    pub fn add_goal(&self, id: &str, text: &str) -> Result<i64> {
        self.0.write_conn(|w| {
            let last: Option<i64> = one(
                w.c,
                "SELECT version FROM item_goals WHERE item_id = ? ORDER BY version DESC LIMIT 1",
                [id],
                |r| r.get(0),
            )?;
            let v = last.unwrap_or(0) + 1;
            w.c.run(
                "INSERT INTO item_goals (item_id, version, text, created) VALUES (?, ?, ?, ?)",
                params![id, v, text, now()],
            )?;
            if let Some(ws) = crate::repo::one(
                w.c,
                "SELECT workspace_id FROM items WHERE id = ?",
                [id],
                |r| r.get::<_, String>(0),
            )? {
                w.publish(steve_types::DomainEvent::from(
                    steve_types::WorkEvent::Item {
                        ws: ws.into(),
                        id: id.into(),
                    },
                ));
            }
            Ok(v)
        })
    }
}

pub struct Deps<'a>(&'a Store);

impl Deps<'_> {
    /// What `item` waits for, in the order they were added.
    pub fn of(&self, item: &str) -> Result<Vec<String>> {
        self.0.read_conn(|c| {
            all(
                c,
                "SELECT dep_id FROM item_deps WHERE item_id = ? ORDER BY created",
                [item],
                |r| r.get(0),
            )
        })
    }

    /// Items waiting for `item`.
    pub fn dependents(&self, item: &str) -> Result<Vec<String>> {
        self.0.read_conn(|c| {
            all(
                c,
                "SELECT item_id FROM item_deps WHERE dep_id = ?",
                [item],
                |r| r.get(0),
            )
        })
    }

    pub fn add(&self, item: &str, dep: &str) -> Result<()> {
        self.add_with_meta(item, dep, "", "manual")?;
        Ok(())
    }

    pub fn add_with_meta(&self, item: &str, dep: &str, reason: &str, source: &str) -> Result<bool> {
        let reason = reason.trim();
        let source = if source.trim().is_empty() {
            "manual"
        } else {
            source.trim()
        };
        self.0.write(|tx| {
            let added = tx.conn.execute(
                "INSERT OR IGNORE INTO item_deps (item_id, dep_id, created, reason, source) VALUES (?, ?, ?, ?, ?)",
                params![item, dep, now(), reason, source],
            )?;
            if added > 0 {
                super::dependency_waits::rearm_in(tx, item)?;
            } else if !reason.is_empty() || source != "manual" {
                tx.conn.execute(
                    "UPDATE item_deps \
                     SET reason = CASE WHEN ?3 <> '' THEN ?3 ELSE reason END, \
                         source = ?4 \
                     WHERE item_id = ?1 AND dep_id = ?2 \
                       AND ((?3 <> '' AND reason <> ?3) OR source <> ?4)",
                    params![item, dep, reason, source],
                )?;
            }
            for target_id in [item, dep] {
                if let Some(ws) = crate::repo::one(
                    tx.conn,
                    "SELECT workspace_id FROM items WHERE id = ?",
                    [target_id],
                    |r| r.get::<_, String>(0),
                )? {
                    tx.emit(steve_types::DomainEvent::from(
                        steve_types::WorkEvent::Item {
                            ws: ws.into(),
                            id: target_id.into(),
                        },
                    ));
                }
            }
            Ok(added > 0)
        })
    }

    /// Atomically checks reachability for cycles and inserts `item -> dep` inside one write transaction.
    pub fn add_checked_with_meta(
        &self,
        item: &str,
        dep: &str,
        reason: &str,
        source: &str,
    ) -> Result<bool> {
        if item == dep {
            return Err(crate::StoreError::DepCycle);
        }
        let reason = reason.trim();
        let source = if source.trim().is_empty() {
            "manual"
        } else {
            source.trim()
        };
        self.0.write(|tx| {
            let already: bool = tx.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM item_deps WHERE item_id = ?1 AND dep_id = ?2)",
                [item, dep],
                |r| r.get(0),
            )?;
            if !already {
                let cycles: bool = tx.conn.query_row(
                    "WITH RECURSIVE reach(id) AS (
                        SELECT ?1
                        UNION
                        SELECT d.dep_id FROM item_deps d JOIN reach r ON d.item_id = r.id
                    )
                    SELECT EXISTS(SELECT 1 FROM reach WHERE id = ?2)",
                    [dep, item],
                    |r| r.get(0),
                )?;
                if cycles {
                    return Err(crate::StoreError::DepCycle);
                }
            }
            let added = tx.conn.execute(
                "INSERT OR IGNORE INTO item_deps (item_id, dep_id, created, reason, source) VALUES (?, ?, ?, ?, ?)",
                params![item, dep, now(), reason, source],
            )?;
            if added > 0 {
                super::dependency_waits::rearm_in(tx, item)?;
            } else if !reason.is_empty() || source != "manual" {
                tx.conn.execute(
                    "UPDATE item_deps \
                     SET reason = CASE WHEN ?3 <> '' THEN ?3 ELSE reason END, \
                         source = ?4 \
                     WHERE item_id = ?1 AND dep_id = ?2 \
                       AND ((?3 <> '' AND reason <> ?3) OR source <> ?4)",
                    params![item, dep, reason, source],
                )?;
            }
            for target_id in [item, dep] {
                if let Some(ws) = crate::repo::one(
                    tx.conn,
                    "SELECT workspace_id FROM items WHERE id = ?",
                    [target_id],
                    |r| r.get::<_, String>(0),
                )? {
                    tx.emit(steve_types::DomainEvent::from(
                        steve_types::WorkEvent::Item {
                            ws: ws.into(),
                            id: target_id.into(),
                        },
                    ));
                }
            }
            Ok(added > 0)
        })
    }

    pub fn remove(&self, item: &str, dep: &str) -> Result<bool> {
        self.0.write(|tx| dep_remove_in(tx, item, dep))
    }
}

/// Removes a single blocking dependency `(item, dep)` inside the caller's write transaction,
/// clearing any lingering closing-phase wait row and emitting item update events when removed.
pub fn dep_remove_in(tx: &mut crate::W<'_>, item: &str, dep: &str) -> Result<bool> {
    let removed = tx.conn.execute(
        "DELETE FROM item_deps WHERE item_id = ? AND dep_id = ?",
        [item, dep],
    )?;
    if removed > 0 {
        super::dependency_waits::clear_closing_wait_if_unblocked_in(tx, item)?;
        emit_items_in(tx, &[item, dep])?;
    }
    Ok(removed > 0)
}

/// Reports whether `item_id` still has any prerequisite in `item_deps` that is not `closed(completed)`.
pub fn has_open_deps_in(r: &mut impl crate::Read, item_id: &str) -> Result<bool> {
    let conn = r.connection();
    let open: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM item_deps d
             LEFT JOIN items p ON p.id = d.dep_id
             WHERE d.item_id = ?1
               AND (p.id IS NULL OR p.phase <> 'closed' OR p.outcome IS NULL OR p.outcome <> 'completed')
         )",
        [item_id],
        |row| row.get(0),
    )?;
    Ok(open)
}

/// Outcome of [`ItemRelations::upsert_link`], distinguishing newly created links from updates to
/// pre-existing links so cycle-reopen undo only deletes links created by that reopen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkUpsert {
    Inserted,
    Updated,
    Unchanged,
}

impl LinkUpsert {
    /// Returns `true` when the link row was newly inserted or had its metadata/source updated.
    pub const fn is_changed(self) -> bool {
        !matches!(self, Self::Unchanged)
    }
}

fn emit_items_in(tx: &mut crate::W<'_>, ids: &[&str]) -> Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    for &target_id in ids {
        if !seen.insert(target_id) {
            continue;
        }
        if let Some(ws) = crate::repo::one(
            tx.conn,
            "SELECT workspace_id FROM items WHERE id = ?",
            [target_id],
            |r| r.get::<_, String>(0),
        )? {
            tx.emit(steve_types::DomainEvent::from(
                steve_types::WorkEvent::Item {
                    ws: ws.into(),
                    id: target_id.into(),
                },
            ));
        }
    }
    Ok(())
}

fn reaches_in(conn: &rusqlite::Connection, from: &str, to: &str) -> Result<bool> {
    Ok(conn.query_row(
        "WITH RECURSIVE reach(id) AS (
            SELECT ?1
            UNION
            SELECT d.dep_id FROM item_deps d JOIN reach r ON d.item_id = r.id
        )
        SELECT EXISTS(SELECT 1 FROM reach WHERE id = ?2)",
        [from, to],
        |r| r.get(0),
    )?)
}

fn ensure_task_in(conn: &rusqlite::Connection, ws: &str, id: &str) -> Result<()> {
    let ok: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1 AND workspace_id = ?2 AND kind = 'task')",
        [id, ws],
        |r| r.get(0),
    )?;
    if !ok {
        return Err(StoreError::NotFound("没有这个事项"));
    }
    Ok(())
}

/// Result of atomically adding or updating a blocking prerequisite in one store write transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddBlocksOutcome {
    Added,
    MetaUpdated,
    Unchanged,
    Cycle,
}

/// Result of atomically retyping an existing item relation inside one store write transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RetypeRelationOutcome {
    NotFound,
    Cycle,
    Noop,
    Retyped {
        effective_source: String,
        unblocked_item: Option<String>,
        blocked_item: Option<String>,
        subject_item: String,
        object_item: String,
    },
}

enum RetypeTxErr {
    Store(StoreError),
    Cycle,
}

impl From<StoreError> for RetypeTxErr {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<rusqlite::Error> for RetypeTxErr {
    fn from(e: rusqlite::Error) -> Self {
        Self::Store(StoreError::from(e))
    }
}

fn decode_relation_props(raw: &str) -> (Option<String>, Option<i64>, Option<i64>) {
    let val: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    let reason = val
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let prev_cycle = val.get("prev_cycle").and_then(Value::as_i64);
    let new_cycle = val.get("new_cycle").and_then(Value::as_i64);
    (reason, prev_cycle, new_cycle)
}

fn canonical_link_endpoints<'a>(
    kind: ItemRelationKind,
    subj: &'a str,
    obj: &'a str,
) -> (&'a str, &'a str) {
    if kind == ItemRelationKind::Relates && obj < subj {
        (obj, subj)
    } else {
        (subj, obj)
    }
}

fn find_relation_in(
    conn: &rusqlite::Connection,
    ws: &str,
    subj: &str,
    obj: &str,
    kind: ItemRelationKind,
) -> Result<Option<(String, String)>> {
    match kind {
        ItemRelationKind::Blocks => one(
            conn,
            "SELECT reason, source FROM item_deps WHERE item_id = ?1 AND dep_id = ?2",
            [subj, obj],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        ),
        ItemRelationKind::Relates => {
            let (subj, obj) = canonical_link_endpoints(kind, subj, obj);
            let found = one(
                conn,
                "SELECT props, source FROM links WHERE workspace_id = ?1 AND subject_type = 'item' AND subject_id = ?2 AND predicate = 'related' AND object_type = 'item' AND object_id = ?3",
                [ws, subj, obj],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )?;
            Ok(found.map(|(props_raw, source)| {
                let (reason, _, _) = decode_relation_props(&props_raw);
                (reason.unwrap_or_default(), source)
            }))
        }
        ItemRelationKind::From => {
            let found = one(
                conn,
                "SELECT props, source FROM links WHERE workspace_id = ?1 AND subject_type = 'item' AND subject_id = ?2 AND predicate = 'from' AND object_type = 'item' AND object_id = ?3",
                [ws, subj, obj],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )?;
            Ok(found.map(|(props_raw, source)| {
                let (reason, _, _) = decode_relation_props(&props_raw);
                (reason.unwrap_or_default(), source)
            }))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn upsert_link_in(
    tx: &mut crate::W<'_>,
    ws: &str,
    item: &str,
    target: &str,
    kind: ItemRelationKind,
    reason: &str,
    source: &str,
    extra_props: Option<Value>,
    override_reason: bool,
    emit: bool,
) -> Result<LinkUpsert> {
    let predicate = match kind {
        ItemRelationKind::Relates => "related",
        ItemRelationKind::From => "from",
        ItemRelationKind::Blocks => {
            return Err(StoreError::Rejected(
                "blocks relation uses item_deps".into(),
            ));
        }
    };
    let extra_map = match extra_props {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    };
    let reason = reason.trim();
    let source = if source.trim().is_empty() {
        "manual"
    } else {
        source.trim()
    };
    let ts = now();

    let (subj, obj) = canonical_link_endpoints(kind, item, target);

    let existing: Option<(String, String)> = one(
        tx.conn,
        "SELECT props, source FROM links WHERE workspace_id = ?1 AND subject_type = 'item' AND subject_id = ?2 AND predicate = ?3 AND object_type = 'item' AND object_id = ?4",
        [ws, subj, predicate, obj],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let outcome = match existing {
        None => {
            let mut props_map = extra_map;
            if !reason.is_empty() {
                props_map.insert("reason".into(), Value::String(reason.to_owned()));
            }
            let props_json = to_json(&Value::Object(props_map))?;
            tx.conn.execute(
                "INSERT INTO links (workspace_id, subject_type, subject_id, predicate, object_type, object_id, props, source, confidence, created)
                 VALUES (?1, 'item', ?2, ?3, 'item', ?4, ?5, ?6, 1.0, ?7)",
                params![ws, subj, predicate, obj, props_json, source, ts],
            )?;
            LinkUpsert::Inserted
        }
        Some((old_props, old_source)) => {
            let old_map = serde_json::from_str::<Value>(&old_props)
                .ok()
                .and_then(|v| match v {
                    Value::Object(m) => Some(m),
                    _ => None,
                })
                .unwrap_or_default();
            let mut next_map = old_map.clone();
            for (k, v) in extra_map {
                next_map.insert(k, v);
            }
            if override_reason {
                if reason.is_empty() {
                    next_map.remove("reason");
                } else {
                    next_map.insert("reason".into(), Value::String(reason.to_owned()));
                }
            } else if !reason.is_empty() {
                next_map.insert("reason".into(), Value::String(reason.to_owned()));
            }
            let next_source = if source == "manual" {
                old_source.as_str()
            } else {
                source
            };
            if next_map == old_map && next_source == old_source {
                LinkUpsert::Unchanged
            } else {
                let next_props = to_json(&Value::Object(next_map))?;
                tx.conn.execute(
                    "UPDATE links SET props = ?5, source = ?6, created = ?7
                     WHERE workspace_id = ?1 AND subject_type = 'item' AND subject_id = ?2 AND predicate = ?3 AND object_type = 'item' AND object_id = ?4",
                    params![ws, subj, predicate, obj, next_props, next_source, ts],
                )?;
                LinkUpsert::Updated
            }
        }
    };

    if outcome.is_changed() && emit {
        emit_items_in(tx, &[item, target])?;
    }
    Ok(outcome)
}

fn delete_link_in(
    tx: &mut crate::W<'_>,
    ws: &str,
    subj: &str,
    obj: &str,
    kind: ItemRelationKind,
) -> Result<bool> {
    let predicate = match kind {
        ItemRelationKind::Relates => "related",
        ItemRelationKind::From => "from",
        ItemRelationKind::Blocks => {
            return Err(StoreError::Rejected(
                "blocks relation uses item_deps".into(),
            ));
        }
    };
    let (subj, obj) = canonical_link_endpoints(kind, subj, obj);
    let removed = tx.conn.execute(
        "DELETE FROM links WHERE workspace_id = ?1 AND subject_type = 'item' AND subject_id = ?2 AND predicate = ?3 AND object_type = 'item' AND object_id = ?4",
        params![ws, subj, predicate, obj],
    )?;
    Ok(removed > 0)
}

pub struct ItemRelations<'a>(&'a Store);

impl ItemRelations<'_> {
    /// Lists outgoing `blocks`, symmetric `relates`, and outgoing `from` links scoped to `ws` (`task` items).
    pub fn list(&self, ws: &str, item: &str) -> Result<Vec<ItemRelation>> {
        self.0.read_conn(|c| {
            let mut out = Vec::new();

            let mut blocks_st = c.prepare_cached(
                "SELECT d.dep_id, d.reason, d.source, d.created
                   FROM item_deps d
                   JOIN items t ON t.id = d.dep_id
                  WHERE d.item_id = ?1 AND t.workspace_id = ?2 AND t.kind = 'task'
                  ORDER BY d.created, d.dep_id",
            )?;
            let block_rows = blocks_st.query_map(params![item, ws], |r| {
                let target: String = r.get(0)?;
                let reason: String = r.get(1)?;
                let source: String = r.get(2)?;
                let created: i64 = r.get(3)?;
                Ok(ItemRelation {
                    item_id: target.into(),
                    kind: ItemRelationKind::Blocks,
                    reason: (!reason.trim().is_empty()).then_some(reason),
                    source,
                    created: Millis(created),
                    prev_cycle: None,
                    new_cycle: None,
                })
            })?;
            for row in block_rows {
                out.push(row?);
            }

            let mut seen_relates = std::collections::BTreeSet::new();
            let mut rel_out_st = c.prepare_cached(
                "SELECT l.object_id, l.props, l.source, l.created
                   FROM links l
                   JOIN items t ON t.id = l.object_id AND t.workspace_id = l.workspace_id AND t.kind = 'task'
                  WHERE l.workspace_id = ?1 AND l.subject_type = 'item' AND l.subject_id = ?2
                    AND l.predicate = 'related' AND l.object_type = 'item'
                  ORDER BY l.created, l.object_id",
            )?;
            let rel_out_rows = rel_out_st.query_map(params![ws, item], |r| {
                let target: String = r.get(0)?;
                let props_raw: String = r.get(1)?;
                let source: String = r.get(2)?;
                let created: i64 = r.get(3)?;
                Ok((target, props_raw, source, created))
            })?;
            for row in rel_out_rows {
                let (target, props_raw, source, created) = row?;
                if seen_relates.insert(target.clone()) {
                    let (reason, prev_cycle, new_cycle) = decode_relation_props(&props_raw);
                    out.push(ItemRelation {
                        item_id: target.into(),
                        kind: ItemRelationKind::Relates,
                        reason,
                        source,
                        created: Millis(created),
                        prev_cycle,
                        new_cycle,
                    });
                }
            }

            let mut rel_in_st = c.prepare_cached(
                "SELECT l.subject_id, l.props, l.source, l.created
                   FROM links l
                   JOIN items t ON t.id = l.subject_id AND t.workspace_id = l.workspace_id AND t.kind = 'task'
                  WHERE l.workspace_id = ?1 AND l.object_type = 'item' AND l.object_id = ?2
                    AND l.predicate = 'related' AND l.subject_type = 'item'
                  ORDER BY l.created, l.subject_id",
            )?;
            let rel_in_rows = rel_in_st.query_map(params![ws, item], |r| {
                let target: String = r.get(0)?;
                let props_raw: String = r.get(1)?;
                let source: String = r.get(2)?;
                let created: i64 = r.get(3)?;
                Ok((target, props_raw, source, created))
            })?;
            for row in rel_in_rows {
                let (target, props_raw, source, created) = row?;
                if seen_relates.insert(target.clone()) {
                    let (reason, prev_cycle, new_cycle) = decode_relation_props(&props_raw);
                    out.push(ItemRelation {
                        item_id: target.into(),
                        kind: ItemRelationKind::Relates,
                        reason,
                        source,
                        created: Millis(created),
                        prev_cycle,
                        new_cycle,
                    });
                }
            }

            let mut from_st = c.prepare_cached(
                "SELECT l.object_id, l.props, l.source, l.created
                   FROM links l
                   JOIN items t ON t.id = l.object_id AND t.workspace_id = l.workspace_id AND t.kind = 'task'
                  WHERE l.workspace_id = ?1 AND l.subject_type = 'item' AND l.subject_id = ?2
                    AND l.predicate = 'from' AND l.object_type = 'item'
                  ORDER BY l.created, l.object_id",
            )?;
            let from_rows = from_st.query_map(params![ws, item], |r| {
                let target: String = r.get(0)?;
                let props_raw: String = r.get(1)?;
                let source: String = r.get(2)?;
                let created: i64 = r.get(3)?;
                Ok((target, props_raw, source, created))
            })?;
            for row in from_rows {
                let (target, props_raw, source, created) = row?;
                let (reason, prev_cycle, new_cycle) = decode_relation_props(&props_raw);
                out.push(ItemRelation {
                    item_id: target.into(),
                    kind: ItemRelationKind::From,
                    reason,
                    source,
                    created: Millis(created),
                    prev_cycle,
                    new_cycle,
                });
            }

            Ok(out)
        })
    }

    /// Atomically verifies reachability for DAG cycles and adds or updates a `blocks` prerequisite inside one write transaction.
    pub fn add_blocks_checked(
        &self,
        ws: &str,
        item: &str,
        dep: &str,
        reason: &str,
        source: &str,
    ) -> Result<AddBlocksOutcome> {
        if item == dep {
            return Ok(AddBlocksOutcome::Cycle);
        }
        let reason_clean = reason.trim();
        let source_clean = if source.trim().is_empty() {
            "manual"
        } else {
            source.trim()
        };
        self.0.write(|tx| {
            ensure_task_in(tx.conn, ws, item)?;
            ensure_task_in(tx.conn, ws, dep)?;
            let existing: Option<(String, String)> = one(
                tx.conn,
                "SELECT reason, source FROM item_deps WHERE item_id = ?1 AND dep_id = ?2",
                [item, dep],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            match existing {
                None => {
                    if reaches_in(tx.conn, dep, item)? {
                        return Ok(AddBlocksOutcome::Cycle);
                    }
                    tx.conn.execute(
                        "INSERT INTO item_deps (item_id, dep_id, created, reason, source) VALUES (?, ?, ?, ?, ?)",
                        params![item, dep, now(), reason_clean, source_clean],
                    )?;
                    super::dependency_waits::rearm_in(tx, item)?;
                    emit_items_in(tx, &[item, dep])?;
                    Ok(AddBlocksOutcome::Added)
                }
                Some((old_reason, old_source)) => {
                    let next_reason = if reason_clean.is_empty() {
                        old_reason.as_str()
                    } else {
                        reason_clean
                    };
                    let next_source = if source_clean == "manual" {
                        old_source.as_str()
                    } else {
                        source_clean
                    };
                    if next_reason != old_reason || next_source != old_source {
                        tx.conn.execute(
                            "UPDATE item_deps SET reason = ?3, source = ?4 WHERE item_id = ?1 AND dep_id = ?2",
                            params![item, dep, next_reason, next_source],
                        )?;
                        emit_items_in(tx, &[item, dep])?;
                        Ok(AddBlocksOutcome::MetaUpdated)
                    } else {
                        Ok(AddBlocksOutcome::Unchanged)
                    }
                }
            }
        })
    }

    /// Atomically verifies the source edge exists, removes it, checks DAG reachability if converting to `Blocks`
    /// (rolling back cleanly on cycle), and writes the target edge inside a single write transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn retype(
        &self,
        ws: &str,
        item_id: &str,
        target: &str,
        from_kind: ItemRelationKind,
        to_kind: ItemRelationKind,
        direction: ItemRelationDirection,
        reason_override: Option<&str>,
    ) -> Result<RetypeRelationOutcome> {
        let (old_subj, old_obj) = match direction {
            ItemRelationDirection::Outgoing => (item_id, target),
            ItemRelationDirection::Incoming => (target, item_id),
        };
        let tx_res = self.0.write::<RetypeRelationOutcome, RetypeTxErr>(|tx| {
            ensure_task_in(tx.conn, ws, item_id)?;
            ensure_task_in(tx.conn, ws, target)?;
            let Some((existing_reason, existing_source)) =
                find_relation_in(tx.conn, ws, old_subj, old_obj, from_kind)?
            else {
                return Ok(RetypeRelationOutcome::NotFound);
            };
            let effective_reason = reason_override
                .map(str::trim)
                .unwrap_or(existing_reason.trim());
            let effective_source = if existing_source.trim().is_empty() {
                "manual".to_owned()
            } else {
                existing_source.trim().to_owned()
            };

            let (new_subj, new_obj) = match to_kind {
                ItemRelationKind::Relates => {
                    if target < item_id {
                        (target, item_id)
                    } else {
                        (item_id, target)
                    }
                }
                // Retyping an incoming `blocks` edge (`target blocks item_id`) to `blocks`
                // intentionally flips edge direction into outgoing (`item_id blocks target`).
                ItemRelationKind::Blocks
                    if direction == ItemRelationDirection::Incoming
                        && from_kind == ItemRelationKind::Blocks =>
                {
                    (item_id, target)
                }
                ItemRelationKind::Blocks | ItemRelationKind::From => match direction {
                    ItemRelationDirection::Outgoing => (item_id, target),
                    ItemRelationDirection::Incoming => (target, item_id),
                },
            };

            if from_kind == to_kind
                && (from_kind == ItemRelationKind::Relates
                    || (old_subj == new_subj && old_obj == new_obj))
            {
                if reason_override.is_none() || effective_reason == existing_reason.trim() {
                    return Ok(RetypeRelationOutcome::Noop);
                }
                let changed = match to_kind {
                    ItemRelationKind::Blocks => {
                        let n = tx.conn.execute(
                            "UPDATE item_deps SET reason = ?3 WHERE item_id = ?1 AND dep_id = ?2 AND reason <> ?3",
                            params![new_subj, new_obj, effective_reason],
                        )?;
                        if n > 0 {
                            emit_items_in(tx, &[new_subj, new_obj])?;
                        }
                        n > 0
                    }
                    ItemRelationKind::Relates | ItemRelationKind::From => upsert_link_in(
                        tx,
                        ws,
                        new_subj,
                        new_obj,
                        to_kind,
                        effective_reason,
                        &effective_source,
                        None,
                        true,
                        true,
                    )?
                    .is_changed(),
                };
                if !changed {
                    return Ok(RetypeRelationOutcome::Noop);
                }
                let (subject_item, object_item) = if to_kind == ItemRelationKind::Relates {
                    (item_id.to_owned(), target.to_owned())
                } else {
                    (new_subj.to_owned(), new_obj.to_owned())
                };
                return Ok(RetypeRelationOutcome::Retyped {
                    effective_source,
                    unblocked_item: None,
                    blocked_item: None,
                    subject_item,
                    object_item,
                });
            }

            // Delete old edge inside the single write transaction BEFORE reachability checks
            // so incoming Blocks -> outgoing Blocks never collides with itself; returning
            // Err(RetypeTxErr::Cycle) below rolls back this deletion atomically.
            match from_kind {
                ItemRelationKind::Blocks => {
                    tx.conn.execute(
                        "DELETE FROM item_deps WHERE item_id = ?1 AND dep_id = ?2",
                        params![old_subj, old_obj],
                    )?;
                    super::dependency_waits::clear_closing_wait_if_unblocked_in(tx, old_subj)?;
                }
                ItemRelationKind::Relates | ItemRelationKind::From => {
                    delete_link_in(tx, ws, old_subj, old_obj, from_kind)?;
                }
            }

            match to_kind {
                ItemRelationKind::Blocks => {
                    if new_subj == new_obj {
                        return Err(RetypeTxErr::Cycle);
                    }
                    let already: bool = tx.conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM item_deps WHERE item_id = ?1 AND dep_id = ?2)",
                        [new_subj, new_obj],
                        |r| r.get(0),
                    )?;
                    if !already {
                        if reaches_in(tx.conn, new_obj, new_subj)? {
                            return Err(RetypeTxErr::Cycle);
                        }
                        tx.conn.execute(
                            "INSERT INTO item_deps (item_id, dep_id, created, reason, source) VALUES (?, ?, ?, ?, ?)",
                            params![new_subj, new_obj, now(), effective_reason, effective_source],
                        )?;
                        super::dependency_waits::rearm_in(tx, new_subj)?;
                    } else if reason_override.is_some() || !effective_reason.is_empty() {
                        // Preserve higher-provenance source (`structured`/`model`) when retyping a `manual` edge.
                        tx.conn.execute(
                            "UPDATE item_deps \
                             SET reason = ?3, \
                                 source = CASE WHEN ?4 = 'manual' THEN source ELSE ?4 END \
                             WHERE item_id = ?1 AND dep_id = ?2",
                            params![new_subj, new_obj, effective_reason, effective_source],
                        )?;
                    }
                }
                ItemRelationKind::Relates | ItemRelationKind::From => {
                    let _ = upsert_link_in(
                        tx,
                        ws,
                        new_subj,
                        new_obj,
                        to_kind,
                        effective_reason,
                        &effective_source,
                        None,
                        reason_override.is_some(),
                        false,
                    )?;
                }
            }

            emit_items_in(tx, &[old_subj, old_obj, new_subj, new_obj])?;
            let unblocked_item = (from_kind == ItemRelationKind::Blocks
                && (to_kind != ItemRelationKind::Blocks || old_subj != new_subj))
            .then(|| old_subj.to_owned());
            let blocked_item = (to_kind == ItemRelationKind::Blocks).then(|| new_subj.to_owned());
            let (subject_item, object_item) = if to_kind == ItemRelationKind::Relates {
                (item_id.to_owned(), target.to_owned())
            } else {
                (new_subj.to_owned(), new_obj.to_owned())
            };
            Ok(RetypeRelationOutcome::Retyped {
                effective_source,
                unblocked_item,
                blocked_item,
                subject_item,
                object_item,
            })
        });
        match tx_res {
            Ok(v) => Ok(v),
            Err(RetypeTxErr::Cycle) => Ok(RetypeRelationOutcome::Cycle),
            Err(RetypeTxErr::Store(e)) => Err(e),
        }
    }

    /// Inserts or updates a non-blocking item link (`Relates` or `From`) in `links`.
    /// Symmetric `Relates` links are canonicalized to `(min(item, target), max(item, target))`.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_link(
        &self,
        ws: &str,
        item: &str,
        target: &str,
        kind: ItemRelationKind,
        reason: &str,
        source: &str,
        extra_props: Option<Value>,
    ) -> Result<LinkUpsert> {
        self.0.write(|tx| {
            ensure_task_in(tx.conn, ws, item)?;
            ensure_task_in(tx.conn, ws, target)?;
            upsert_link_in(
                tx,
                ws,
                item,
                target,
                kind,
                reason,
                source,
                extra_props,
                false,
                true,
            )
        })
    }

    /// Removes a non-blocking relation row (`Relates` or `From`) from `links`.
    pub fn remove_link(
        &self,
        ws: &str,
        item: &str,
        target: &str,
        kind: ItemRelationKind,
    ) -> Result<bool> {
        self.0
            .write(|tx| remove_link_in(tx, ws, item, target, kind))
    }

    /// Removes the cycle-reopen self-link `(item, from, item)` matching `new_cycle`.
    pub fn remove_cycle_reopen_from(&self, ws: &str, item: &str, new_cycle: i64) -> Result<bool> {
        self.0
            .write(|tx| remove_cycle_reopen_from_in(tx, ws, item, new_cycle))
    }
}

/// Removes a non-blocking relation row (`Relates` or `From`) inside the caller's write transaction,
/// using canonical `(min, max)` endpoints for symmetric `Relates` links.
pub fn remove_link_in(
    tx: &mut crate::W<'_>,
    ws: &str,
    item: &str,
    target: &str,
    kind: ItemRelationKind,
) -> Result<bool> {
    let removed = delete_link_in(tx, ws, item, target, kind)?;
    if removed {
        emit_items_in(tx, &[item, target])?;
    }
    Ok(removed)
}

/// Removes the cycle-reopen self-link `(item, from, item)` matching `new_cycle` inside `tx`.
pub fn remove_cycle_reopen_from_in(
    tx: &mut crate::W<'_>,
    ws: &str,
    item: &str,
    new_cycle: i64,
) -> Result<bool> {
    use crate::contract::Q;
    use sea_query::{Expr, ExprTrait, Query};

    let existing: Option<String> = tx.one(
        Query::select()
            .column("props")
            .from("links")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("subject_type").eq("item"))
            .and_where(Expr::col("subject_id").eq(item))
            .and_where(Expr::col("predicate").eq("from"))
            .and_where(Expr::col("object_type").eq("item"))
            .and_where(Expr::col("object_id").eq(item)),
        |r| r.get(0),
    )?;
    let matches = existing.as_deref().is_some_and(|raw| {
        serde_json::from_str::<serde_json::Value>(raw)
            .ok()
            .and_then(|v| v.get("new_cycle").and_then(serde_json::Value::as_i64))
            == Some(new_cycle)
    });
    if !matches {
        return Ok(false);
    }
    let removed = tx.exec(
        Query::delete()
            .from_table("links")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("subject_type").eq("item"))
            .and_where(Expr::col("subject_id").eq(item))
            .and_where(Expr::col("predicate").eq("from"))
            .and_where(Expr::col("object_type").eq("item"))
            .and_where(Expr::col("object_id").eq(item)),
    )?;
    if removed > 0 {
        tx.emit(steve_types::DomainEvent::from(
            steve_types::WorkEvent::Item {
                ws: ws.into(),
                id: item.into(),
            },
        ));
    }
    Ok(removed > 0)
}

pub struct Timeline<'a>(&'a Store);

impl Timeline<'_> {
    pub fn add(
        &self,
        item_id: &str,
        actor: &str,
        kind: &str,
        text: &str,
        session_id: Option<&str>,
        files: &[FileRef],
    ) -> Result<()> {
        self.0
            .write(|w| timeline_add(w, item_id, actor, kind, text, session_id, files))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_coded(
        &self,
        item_id: &str,
        actor: &str,
        kind: &str,
        text: &str,
        session_id: Option<&str>,
        files: &[FileRef],
        code: &str,
        params: &serde_json::Value,
    ) -> Result<()> {
        let params = to_json(params)?;
        self.0.write(|w| {
            timeline_add_coded(
                w,
                item_id,
                actor,
                kind,
                text,
                session_id,
                files,
                Some(code),
                Some(&params),
            )
        })
    }

    pub fn list(&self, item_id: &str) -> Result<Vec<TimelineEntry>> {
        self.0.read_conn(|c| {
            all(
                c,
                "SELECT id, ts, actor, kind, text, session_id, files, code, params FROM timeline WHERE item_id = ? ORDER BY id",
                [item_id],
                |r| {
                    Ok(TimelineEntry {
                        id: r.get(0)?,
                        ts: r.get(1)?,
                        actor: r.get(2)?,
                        kind: r.get(3)?,
                        text: r.get(4)?,
                        session_id: r.get(5)?,
                        files: json_or(r.get(6)?, Vec::new()),
                        code: r.get(7)?,
                        params: json_or(r.get(8)?, None),
                    })
                },
            )
        })
    }
}

pub struct Artifacts<'a>(&'a Store);

impl Artifacts<'_> {
    pub fn add(
        &self,
        item_id: &str,
        kind: &str,
        title: &str,
        location: Option<&str>,
    ) -> Result<()> {
        self.add_as(item_id, kind, title, location, None)
    }

    /// `role`: `record` for an output that documents the work (a self-check screenshot, a log) rather than
    /// being its result, `result` for one said to be the result; one the agent said nothing about gets no row
    /// (the page then judges it by its title, as it does outputs from before roles).
    pub fn add_as(
        &self,
        item_id: &str,
        kind: &str,
        title: &str,
        location: Option<&str>,
        role: Option<&str>,
    ) -> Result<()> {
        self.0
            .write(|w| artifact_add_in(w, item_id, kind, title, location, role))
    }

    /// `(artifact id, role)` of the item's outputs the agent said a role for.
    pub fn roles(&self, item_id: &str) -> Result<Vec<(String, String)>> {
        self.0.read_conn(|c| {
            all(
                c,
                "SELECT r.artifact_id, r.role FROM artifact_roles r JOIN artifacts a ON a.id = r.artifact_id WHERE a.item_id = ? ORDER BY a.created, a.rowid",
                [item_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
    }

    pub fn list(&self, item_id: &str) -> Result<Vec<Artifact>> {
        self.0.read_conn(|c| {
            all(
                c,
                // Only an exact URL registered by this Hub can associate an artifact. Checking
                // both item and its current workspace also invalidates stale associations after
                // an item move. Old paths and external URLs remain ordinary legacy artifacts.
                "SELECT a.*, (SELECT d.id FROM deliveries d JOIN items i ON i.id=a.item_id AND i.workspace_id=d.workspace_id WHERE d.url=a.location AND d.item_id=a.item_id) AS delivery_id FROM artifacts a WHERE a.item_id = ? ORDER BY a.created, a.rowid",
                [item_id],
                |r| {
                    Ok(Artifact {
                        id: r.get("id")?,
                        item_id: r.get("item_id")?,
                        kind: r.get("kind")?,
                        title: r.get("title")?,
                        location: r.get("location")?,
                        delivery_id: r.get("delivery_id")?,
                        created: r.get("created")?,
                    })
                },
            )
        })
    }
}

/// Adds an artifact and its role inside the caller's transaction. Collaboration uses this with its
/// durable unit result and the child's closing intent, so all delivery evidence commits together.
pub fn artifact_add_in(
    w: &mut crate::W<'_>,
    item_id: &str,
    kind: &str,
    title: &str,
    location: Option<&str>,
    role: Option<&str>,
) -> Result<()> {
    use sea_query::Query;
    let id = uid("art");
    w.exec(
        Query::insert()
            .into_table("artifacts")
            .columns(["id", "item_id", "kind", "title", "location", "created"])
            .values_panic([
                id.as_str().into(),
                item_id.into(),
                kind.into(),
                title.into(),
                location.into(),
                now().into(),
            ]),
    )?;
    if let Some(role) = role.filter(|r| ["record", "result"].contains(r)) {
        w.exec(
            Query::insert()
                .into_table("artifact_roles")
                .columns(["artifact_id", "role"])
                .values_panic([id.as_str().into(), role.into()]),
        )?;
    }
    let workspace = crate::item_repo::item_workspace(w, item_id)?
        .ok_or(crate::StoreError::NotFound("没有这个事项"))?;
    super::kinds::add_delivery_labels(
        w.conn,
        &workspace,
        item_id,
        &super::kinds::output_deliveries(kind, title, location, role),
    )?;
    w.emit(steve_types::WorkEvent::Item {
        ws: workspace.into(),
        id: item_id.into(),
    });
    Ok(())
}

/// The `item_marks` row for a status change; the actor is unknown at this layer (`""`).
pub(super) fn mark_phase_change(
    c: &rusqlite::Connection,
    ws: &str,
    item: &str,
    ts: i64,
    from: Option<&str>,
    to: &str,
) -> Result<()> {
    super::stats::mark_in(
        c,
        &crate::NewMark {
            workspace_id: ws.into(),
            item_id: item.into(),
            ts,
            kind: "status".into(),
            from_v: from.map(Into::into),
            to_v: Some(to.into()),
            ..Default::default()
        },
    )?;
    Ok(())
}

/// [`Items::patch`] inside the caller's transaction (the event goes out after its commit).
pub fn item_patch_in(tx: &mut crate::W<'_>, id: &str, p: &ItemPatch) -> Result<Option<Item>> {
    if patch_on(tx.conn, id, p)? {
        if let Some(ws) = crate::repo::one(
            tx.conn,
            "SELECT workspace_id FROM items WHERE id = ?",
            [id],
            |r| r.get::<_, String>(0),
        )? {
            tx.emit(steve_types::DomainEvent::from(
                steve_types::WorkEvent::Item {
                    ws: ws.into(),
                    id: id.into(),
                },
            ));
        }
    }
    one(tx.conn, ITEM, [id], Item::from_row)
}

/// The patch's writes on a connection already in a transaction; `false` for an empty patch.
fn patch_on(c: &rusqlite::Connection, id: &str, p: &ItemPatch) -> Result<bool> {
    let plan = p.plan.as_ref().map(to_json).transpose()?;
    let snooze = match &p.snooze {
        None => None,
        Some(None) => Some(None),
        Some(Some(s)) => Some(Some(to_json(s)?)),
    };
    let title_fallback = p.title_fallback.or_else(|| p.title.as_ref().map(|_| false));
    let mut s = Sets::default();
    s.val("title", p.title.clone())
        .val("title_fallback", title_fallback)
        .val("plan", plan)
        .null("cwd", p.cwd.clone())
        .null("branch", p.branch.clone())
        .val("priority", p.priority.clone())
        .val("archived", p.archived)
        .null("accept_mode", p.accept_mode.clone())
        .null("bot_id", p.bot_id.clone())
        .null("project_id", p.project_id.clone())
        .val("star", p.star)
        .null("due", p.due.clone())
        .null("snooze", snooze);
    if s.is_empty() {
        return Ok(false);
    }
    let t = now();
    c.run(
        &format!("UPDATE items SET {}, updated = ? WHERE id = ?", s.sql()),
        rusqlite::params_from_iter(s.params([t.into(), id.to_string().into()])),
    )?;
    Ok(true)
}

/// [`Timeline::add`] (no attachments) inside the caller's transaction.
pub fn timeline_add_in(
    w: &mut crate::W<'_>,
    item_id: &str,
    actor: &str,
    kind: &str,
    text: &str,
    session_id: Option<&str>,
) -> Result<()> {
    timeline_add(w, item_id, actor, kind, text, session_id, &[])
}

#[allow(clippy::too_many_arguments)]
fn timeline_add_coded(
    w: &mut crate::W<'_>,
    item_id: &str,
    actor: &str,
    kind: &str,
    text: &str,
    session_id: Option<&str>,
    files: &[FileRef],
    code: Option<&str>,
    params: Option<&str>,
) -> Result<()> {
    crate::item_repo::store_timeline_coded(
        w,
        item_id,
        actor,
        kind,
        text,
        session_id,
        file_refs(files)?.as_deref(),
        code,
        params,
        now(),
    )?;
    if let Some(ws) = crate::item_repo::item_workspace(w, item_id)? {
        w.emit(steve_types::WorkEvent::Item {
            ws: ws.into(),
            id: item_id.into(),
        });
    }
    Ok(())
}

fn timeline_add(
    w: &mut crate::W<'_>,
    item_id: &str,
    actor: &str,
    kind: &str,
    text: &str,
    session_id: Option<&str>,
    files: &[FileRef],
) -> Result<()> {
    timeline_add_coded(w, item_id, actor, kind, text, session_id, files, None, None)
}

/// The persisted result of an item cycle transition.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LifecycleWrite {
    pub phase: ItemPhase,
    pub cycle: i64,
    pub delivery_revision: i64,
    pub outcome: Option<String>,
    pub acceptance: Option<String>,
    pub closing: Option<steve_types::CloseRequest>,
    pub closed_at: Option<i64>,
    pub closed_reason: Option<String>,
}

/// Checks the owner's precondition under the same write lock as the cycle commit.
pub fn require_item_revision_in(
    w: &mut crate::W<'_>,
    id: &str,
    cycle: i64,
    revision: i64,
    phase: ItemPhase,
) -> Result<()> {
    let matches: bool = w.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM items WHERE id=? AND cycle=? AND cas_revision=? AND phase=?)",
        params![id, cycle, revision, phase.as_str()],
        |r| r.get(0),
    )?;
    if !matches {
        return Err(crate::StoreError::Conflict("item revision changed".into()));
    }
    Ok(())
}

/// Retires undispatched work with a finished cycle. Keep the person's queued text and files in
/// dispatch history, and leave already submitted work to its original receipt.
pub fn finish_item_dispatch_in(w: &mut crate::W<'_>, id: &str, cycle: i64) -> Result<u64> {
    let sessions = all(
        w.conn,
        "SELECT id FROM sessions WHERE item_id=?",
        [id],
        |r| r.get::<_, String>(0),
    )?;
    let at = now();
    for session in sessions {
        w.conn.execute(
            "INSERT INTO session_dispatch (id,session_id,text,via,created,files,state,updated)
             SELECT id,session_id,text,via,created,files,'cancelled',? FROM queued
             WHERE session_id=? AND via NOT IN ('steve','resumed:steve')
             ON CONFLICT(id) DO UPDATE SET state='cancelled',updated=excluded.updated
             WHERE session_dispatch.state='claimed'",
            params![at, session],
        )?;
        super::sessions::discard_queue_in(w, &session)?;
        w.conn
            .execute("DELETE FROM session_resume WHERE session_id=?", [&session])?;
    }
    w.conn.execute(
        "DELETE FROM item_dependency_waits WHERE item_id=? AND cycle=? AND state='waiting'",
        params![id, cycle],
    )?;
    w.conn.execute(
        "UPDATE item_operations SET status='waived', required=0, updated=?
         WHERE item_id=? AND cycle=? AND status='pending'",
        params![at, id, cycle],
    )?;
    let immediate_cancels = w.conn.execute(
        "UPDATE runtime_attempts SET cancel_requested=1,cancel_after_prompt=0,revision=revision+1,updated=?
         WHERE state<>'finished' AND (cancel_requested=0 OR cancel_after_prompt=1) AND turn_id IN (
          SELECT t.turn_id FROM runtime_turns t JOIN sessions s ON s.id=t.session_id
          WHERE s.item_id=?
         )",
        params![at, id],
    )? as u64;
    w.conn.execute(
        "UPDATE gh_effects SET state=CASE WHEN state='pending' THEN 'failed' ELSE state END,
         next_at=NULL,last_error='item cycle closed',updated=?
         WHERE state IN ('pending','unknown') AND kind IN ('open','merge')
           AND decision_id IN (SELECT id FROM decisions WHERE item_id=?)",
        params![at, id],
    )?;
    Ok(immediate_cancels)
}

/// Writes one lifecycle step of `id` inside the caller's transaction (stats mark a status change as
/// [`Items::patch`] does). Returns the item as written.
pub fn lifecycle_write_in(
    w: &mut crate::W<'_>,
    id: &str,
    step: &LifecycleWrite,
) -> Result<Option<Item>> {
    use crate::contract::Q;
    use sea_query::{Expr, ExprTrait, Query};

    let before: Option<(String, String, String, Option<String>)> = w.one(
        Query::select()
            .columns(["workspace_id", "kind", "phase", "outcome"])
            .from("items")
            .and_where(Expr::col("id").eq(id)),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let Some((ws, kind, old_phase, old_outcome)) = before else {
        return Ok(None);
    };
    let closing = step.closing.as_ref().map(to_json).transpose()?;
    let at = now();
    let mut update = Query::update();
    update
        .table("items")
        .values([
            ("phase", step.phase.as_str().into()),
            ("cycle", step.cycle.into()),
            ("revision", step.delivery_revision.into()),
            ("outcome", step.outcome.as_deref().into()),
            ("acceptance", step.acceptance.as_deref().into()),
            ("closing", closing.into()),
            ("closed_at", step.closed_at.into()),
            ("closed_reason", step.closed_reason.as_deref().into()),
            ("updated", at.into()),
        ])
        .and_where(Expr::col("id").eq(id));
    w.exec(&update)?;
    let before = old_outcome.as_deref().unwrap_or(&old_phase);
    let after = step
        .outcome
        .as_deref()
        .unwrap_or_else(|| step.phase.as_str());
    if kind == "task" && before != after {
        mark_phase_change(w.conn, &ws, id, at, Some(before), after)?;
    }
    w.emit(steve_types::DomainEvent::from(
        steve_types::WorkEvent::Item {
            ws: ws.as_str().into(),
            id: id.into(),
        },
    ));
    crate::goals::maybe_emit_item_watch(w, &ws, id)?;
    one(w.conn, ITEM, [id], Item::from_row)
}

/// Sets `archived` on an item inside the caller's write transaction.
pub fn item_set_archived_in(w: &mut crate::W<'_>, id: &str, archived: bool) -> Result<()> {
    use sea_query::{Expr, ExprTrait, Query};

    w.exec(
        Query::update()
            .table("items")
            .value("archived", if archived { 1_i64 } else { 0_i64 })
            .and_where(Expr::col("id").eq(id)),
    )?;
    Ok(())
}

/// Reads a full `Item` row inside the caller's read or write transaction.
pub fn item_get_in(r: &mut impl crate::Read, id: &str) -> Result<Option<Item>> {
    one(r.connection(), ITEM, [id], Item::from_row)
}

/// Removes internal deferred opening entries (`deferred_start:{cycle}` / `deferred_supplement:{cycle}`)
/// recorded for an undone reopen cycle so a later legitimate reopen of the same cycle cannot replay them.
pub fn delete_deferred_openings_in(w: &mut crate::W<'_>, item_id: &str, cycle: i64) -> Result<u64> {
    use sea_query::{Expr, ExprTrait, Query};

    let start_kind = format!("deferred_start:{cycle}");
    let supp_kind = format!("deferred_supplement:{cycle}");
    w.exec(
        Query::delete()
            .from_table("timeline")
            .and_where(Expr::col("item_id").eq(item_id))
            .and_where(Expr::col("kind").is_in([start_kind, supp_kind])),
    )
}

/// Removes consumed internal `deferred_supplement:{cycle}` entries so subsequent dependency wakes
/// in the same cycle do not replay already-delivered supplements or attachments.
pub fn delete_deferred_supplements_in(
    w: &mut crate::W<'_>,
    item_id: &str,
    cycle: i64,
) -> Result<u64> {
    use sea_query::{Expr, ExprTrait, Query};

    let supp_kind = format!("deferred_supplement:{cycle}");
    w.exec(
        Query::delete()
            .from_table("timeline")
            .and_where(Expr::col("item_id").eq(item_id))
            .and_where(Expr::col("kind").eq(supp_kind)),
    )
}

/// Reports whether `item_id` already has workflow runs or deliveries recorded for `cycle`.
pub fn has_cycle_progress_in(r: &mut impl crate::Read, item_id: &str, cycle: i64) -> Result<bool> {
    let conn = r.connection();
    let progressed: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM wf_runs WHERE parent_item_id = ?1 AND parent_cycle = ?2)
             OR EXISTS(SELECT 1 FROM item_delivery_refs WHERE item_id = ?1 AND cycle = ?2)
             OR EXISTS(
                 SELECT 1 FROM deliveries d
                 JOIN sessions s ON s.id = d.session_id
                 WHERE d.item_id = ?1 AND s.cycle = ?2
             )",
        params![item_id, cycle],
        |row| row.get(0),
    )?;
    Ok(progressed)
}

/// Records a cycle that ended; `false` when this cycle was already recorded (a cycle closes once).
#[allow(clippy::too_many_arguments)]
pub fn item_cycle_add_in(
    w: &mut crate::W<'_>,
    item_id: &str,
    cycle: i64,
    revision: i64,
    outcome: &str,
    acceptance: Option<&str>,
    reason: Option<&str>,
    closed: i64,
    owner_revision: Option<i64>,
) -> Result<bool> {
    use sea_query::{OnConflict, Query};

    let n = w.exec(
        Query::insert()
            .into_table("item_cycles")
            .columns([
                "item_id",
                "cycle",
                "revision",
                "outcome",
                "acceptance",
                "reason",
                "closed",
                "source",
                "owner_revision",
            ])
            .values_panic([
                item_id.into(),
                cycle.into(),
                revision.into(),
                outcome.into(),
                acceptance.into(),
                reason.into(),
                closed.into(),
                "live".into(),
                owner_revision.into(),
            ])
            .on_conflict(
                OnConflict::columns(["item_id", "cycle"])
                    .do_nothing()
                    .to_owned(),
            ),
    )?;
    Ok(n == 1)
}

/// One ended cycle of an item.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ItemCycle {
    pub cycle: i64,
    pub revision: i64,
    pub outcome: String,
    pub acceptance: Option<String>,
    pub reason: Option<String>,
    pub closed: i64,
    pub source: String,
}

impl Items<'_> {
    pub fn owner_finish_recorded(&self, item: &str, cycle: i64, revision: i64) -> Result<bool> {
        self.0.read_conn(|c| c.query_row(
            "SELECT EXISTS(SELECT 1 FROM item_cycles WHERE item_id=? AND cycle=? AND owner_revision=?)",
            params![item, cycle, revision],
            |row| row.get(0),
        ).map_err(Into::into))
    }

    /// The ended cycles of an item, oldest first.
    pub fn cycles(&self, id: &str) -> Result<Vec<ItemCycle>> {
        self.0.read_conn(|c| {
            all(
                c,
                "SELECT cycle, revision, outcome, acceptance, reason, closed, source FROM item_cycles WHERE item_id = ? ORDER BY cycle",
                [id],
                |r| {
                    Ok(ItemCycle {
                        cycle: r.get(0)?,
                        revision: r.get(1)?,
                        outcome: r.get(2)?,
                        acceptance: r.get(3)?,
                        reason: r.get(4)?,
                        closed: r.get(5)?,
                        source: r.get(6)?,
                    })
                },
            )
        })
    }

    /// Items of every workspace whose closing waits to be committed.
    pub fn closing_ids(&self) -> Result<Vec<String>> {
        self.0.read_conn(|c| {
            all(
                c,
                "SELECT id FROM items WHERE phase = 'closing' ORDER BY updated",
                [],
                |r| r.get(0),
            )
        })
    }
}

impl Items<'_> {
    /// The operations of one cycle of an item, oldest first.
    pub fn operations(&self, item_id: &str, cycle: i64) -> Result<Vec<crate::ItemOperation>> {
        self.0
            .read(|r| crate::operation_repo::for_cycle(r, item_id, cycle))
    }

    pub fn operation(&self, id: &str) -> Result<Option<crate::ItemOperation>> {
        self.0.read(|r| crate::operation_repo::get(r, id))
    }

    /// Every operation of `kind` in `status`, oldest first.
    pub fn operations_with(&self, kind: &str, status: &str) -> Result<Vec<crate::ItemOperation>> {
        self.0
            .read(|r| crate::operation_repo::with_status(r, kind, status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::views::Views;
    use crate::{NewBot, NewItem, NoPublisher, WS};
    use tempfile::tempdir;

    fn test_store() -> (tempfile::TempDir, Store, String) {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.sqlite3"), NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        let bot = store
            .bots()
            .create(
                WS,
                &NewBot {
                    name: "Dev".into(),
                    harness: "claude-code".into(),
                    ..Default::default()
                },
                "owner",
            )
            .unwrap();
        (dir, store, bot.unwrap().id)
    }

    fn new_task(store: &Store, bot_id: &str, title: &str) -> String {
        let feat_tag = store
            .tags()
            .kinds(WS)
            .unwrap()
            .into_iter()
            .find(|t| t.name == "feat")
            .expect("feat tag")
            .id;
        store
            .items()
            .create(
                WS,
                &NewItem {
                    title: title.into(),
                    goal: title.into(),
                    bot_id: bot_id.into(),
                    project_id: None,
                    kind: None,
                    phase: None,
                    source: None,
                    parent: None,
                    tags: vec![feat_tag],
                    requested_by: Some("owner".into()),
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Requested {
                        by: steve_types::RequestedBy::Member { id: "owner".into() },
                    },
                },
            )
            .unwrap()
            .unwrap()
            .id
    }

    #[test]
    fn relates_upsert_and_remove_use_canonical_order_and_clear_deferred_supplements() {
        let (_dir, store, bot_id) = test_store();
        let a = new_task(&store, &bot_id, "A");
        let b = new_task(&store, &bot_id, "B");
        let (lo, hi) = if a < b {
            (a.as_str(), b.as_str())
        } else {
            (b.as_str(), a.as_str())
        };

        assert_eq!(
            store
                .item_relations()
                .upsert_link(WS, hi, lo, ItemRelationKind::Relates, "ctx", "manual", None)
                .unwrap(),
            LinkUpsert::Inserted
        );
        // Stored strictly under canonical (min, max).
        let stored: (String, String) = store
            .read_conn(|c| {
                Ok(c.query_row(
                    "SELECT subject_id, object_id FROM links WHERE workspace_id=?1 AND predicate='related'",
                    [WS],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(stored, (lo.to_owned(), hi.to_owned()));
        assert_eq!(
            store
                .item_relations()
                .upsert_link(WS, lo, hi, ItemRelationKind::Relates, "ctx", "manual", None)
                .unwrap(),
            LinkUpsert::Unchanged
        );
        assert_eq!(
            store
                .item_relations()
                .upsert_link(
                    WS,
                    hi,
                    lo,
                    ItemRelationKind::Relates,
                    "ctx2",
                    "manual",
                    None
                )
                .unwrap(),
            LinkUpsert::Updated
        );
        // Single canonical DELETE removes regardless of argument order.
        assert!(
            store
                .item_relations()
                .remove_link(WS, hi, lo, ItemRelationKind::Relates)
                .unwrap()
        );
        assert!(
            !store
                .item_relations()
                .remove_link(WS, lo, hi, ItemRelationKind::Relates)
                .unwrap()
        );

        // delete_deferred_supplements_in clears only deferred_supplement:{cycle}.
        store
            .write(|w| {
                crate::item_repo::store_timeline(
                    w,
                    &a,
                    "me",
                    "deferred_start:1",
                    "open",
                    None,
                    None,
                    1,
                )?;
                crate::item_repo::store_timeline(
                    w,
                    &a,
                    "me",
                    "deferred_supplement:1",
                    "s1",
                    None,
                    None,
                    2,
                )?;
                crate::item_repo::store_timeline(
                    w,
                    &a,
                    "me",
                    "deferred_supplement:2",
                    "s2",
                    None,
                    None,
                    3,
                )?;
                let deleted = delete_deferred_supplements_in(w, &a, 1)?;
                assert_eq!(deleted, 1);
                Ok::<_, crate::StoreError>(())
            })
            .unwrap();
        let kinds: Vec<String> = store
            .read_conn(|c| {
                let mut st =
                    c.prepare("SELECT kind FROM timeline WHERE item_id=?1 ORDER BY kind")?;
                let rows = st.query_map([&a], |r| r.get(0))?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .unwrap();
        assert!(kinds.contains(&"deferred_start:1".to_owned()));
        assert!(!kinds.contains(&"deferred_supplement:1".to_owned()));
        assert!(kinds.contains(&"deferred_supplement:2".to_owned()));
    }

    #[test]
    fn concurrent_add_blocks_checked_prevents_cycles_and_removes_once() {
        let (_dir, store, bot_id) = test_store();
        let a = new_task(&store, &bot_id, "Item A");
        let b = new_task(&store, &bot_id, "Item B");

        let barrier = std::sync::Barrier::new(2);
        let (res_ab, res_ba) = std::thread::scope(|s| {
            let h1 = s.spawn(|| {
                barrier.wait();
                store
                    .item_relations()
                    .add_blocks_checked(WS, &a, &b, "ab", "manual")
                    .unwrap()
            });
            let h2 = s.spawn(|| {
                barrier.wait();
                store
                    .item_relations()
                    .add_blocks_checked(WS, &b, &a, "ba", "manual")
                    .unwrap()
            });
            (h1.join().unwrap(), h2.join().unwrap())
        });

        let added = usize::from(res_ab == AddBlocksOutcome::Added)
            + usize::from(res_ba == AddBlocksOutcome::Added);
        let cycled = usize::from(res_ab == AddBlocksOutcome::Cycle)
            + usize::from(res_ba == AddBlocksOutcome::Cycle);
        assert_eq!((added, cycled), (1, 1), "exactly one direction must cycle");
        assert!(store.deps().of(&a).unwrap().is_empty() || store.deps().of(&b).unwrap().is_empty());

        let winner = if res_ab == AddBlocksOutcome::Added {
            (&a, &b)
        } else {
            (&b, &a)
        };
        assert!(store.deps().remove(winner.0, winner.1).unwrap());
        assert!(!store.deps().remove(winner.0, winner.1).unwrap());
    }

    #[test]
    fn retype_checks_source_rolls_back_cycles_preserves_orientation_and_counts_match() {
        let (_dir, store, bot_id) = test_store();
        let a = new_task(&store, &bot_id, "Task A");
        let b = new_task(&store, &bot_id, "Task B");
        let c = new_task(&store, &bot_id, "Task C");
        let chat = store
            .items()
            .create(
                WS,
                &NewItem {
                    title: "Chat Item".into(),
                    goal: "chat".into(),
                    bot_id: bot_id.clone(),
                    project_id: None,
                    kind: Some("chat".into()),
                    phase: None,
                    source: None,
                    parent: None,
                    tags: Vec::new(),
                    requested_by: Some("owner".into()),
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Requested {
                        by: steve_types::RequestedBy::Member { id: "owner".into() },
                    },
                },
            )
            .unwrap()
            .unwrap()
            .id;

        // 1. Missing source returns NotFound and writes nothing.
        assert_eq!(
            store
                .item_relations()
                .retype(
                    WS,
                    &a,
                    &b,
                    ItemRelationKind::Relates,
                    ItemRelationKind::Blocks,
                    ItemRelationDirection::Outgoing,
                    None,
                )
                .unwrap(),
            RetypeRelationOutcome::NotFound
        );
        assert!(store.item_relations().list(WS, &a).unwrap().is_empty());

        // 2. Canonical Relates dedupe: repeated insert is no-op, reverse key deduplicated.
        assert_eq!(
            store
                .item_relations()
                .upsert_link(WS, &b, &a, ItemRelationKind::Relates, "ctx", "manual", None)
                .unwrap(),
            LinkUpsert::Inserted
        );
        assert_eq!(
            store
                .item_relations()
                .upsert_link(WS, &a, &b, ItemRelationKind::Relates, "ctx", "manual", None)
                .unwrap(),
            LinkUpsert::Unchanged
        );
        assert_eq!(store.item_relations().list(WS, &a).unwrap().len(), 1);
        assert_eq!(store.item_relations().list(WS, &b).unwrap().len(), 1);

        // 3. Cycle rollback on retype: A blocks B, B blocks C, C relates A -> try retype C relates->blocks A -> Cycle & relates kept!
        assert_eq!(
            store
                .item_relations()
                .add_blocks_checked(WS, &a, &b, "ab", "manual")
                .unwrap(),
            AddBlocksOutcome::Added
        );
        assert_eq!(
            store
                .item_relations()
                .add_blocks_checked(WS, &b, &c, "bc", "manual")
                .unwrap(),
            AddBlocksOutcome::Added
        );
        assert_eq!(
            store
                .item_relations()
                .upsert_link(WS, &c, &a, ItemRelationKind::Relates, "ca", "manual", None)
                .unwrap(),
            LinkUpsert::Inserted
        );
        assert_eq!(
            store
                .item_relations()
                .retype(
                    WS,
                    &c,
                    &a,
                    ItemRelationKind::Relates,
                    ItemRelationKind::Blocks,
                    ItemRelationDirection::Outgoing,
                    None,
                )
                .unwrap(),
            RetypeRelationOutcome::Cycle
        );
        // Old relates link between C and A must still exist intact!
        assert!(
            store
                .item_relations()
                .list(WS, &c)
                .unwrap()
                .iter()
                .any(|r| r.item_id.as_str() == a && r.kind == ItemRelationKind::Relates)
        );
        assert!(store.deps().of(&c).unwrap().is_empty());

        // 4. Incoming Blocks -> Outgoing Blocks (flip B->C to C->B): no false self-cycle!
        let flipped = store
            .item_relations()
            .retype(
                WS,
                &c,
                &b,
                ItemRelationKind::Blocks,
                ItemRelationKind::Blocks,
                ItemRelationDirection::Incoming,
                None,
            )
            .unwrap();
        assert!(matches!(flipped, RetypeRelationOutcome::Retyped { .. }));
        assert_eq!(store.deps().of(&c).unwrap(), vec![b.clone()]);
        assert!(store.deps().of(&b).unwrap().is_empty());

        // 5. Incoming Blocks -> From preserves subject=dependent(C) and object=item(B)!
        let to_from = store
            .item_relations()
            .retype(
                WS,
                &b,
                &c,
                ItemRelationKind::Blocks,
                ItemRelationKind::From,
                ItemRelationDirection::Incoming,
                None,
            )
            .unwrap();
        assert!(matches!(to_from, RetypeRelationOutcome::Retyped { .. }));
        assert!(store.deps().of(&c).unwrap().is_empty());
        assert!(
            store
                .item_relations()
                .list(WS, &c)
                .unwrap()
                .iter()
                .any(|r| r.item_id.as_str() == b && r.kind == ItemRelationKind::From)
        );
        assert!(
            !store
                .item_relations()
                .list(WS, &b)
                .unwrap()
                .iter()
                .any(|r| r.item_id.as_str() == c && r.kind == ItemRelationKind::From)
        );

        // 6. relations_count view parity with ItemRelations::list (including multi-kind on A & ignoring chat links).
        assert_eq!(
            store
                .item_relations()
                .upsert_link(
                    WS,
                    &a,
                    &b,
                    ItemRelationKind::From,
                    "origin",
                    "structured",
                    None
                )
                .unwrap(),
            LinkUpsert::Inserted
        );
        let _ = store.write(|tx| {
            tx.conn.execute(
                "INSERT INTO links (workspace_id, subject_type, subject_id, predicate, object_type, object_id, props, source, confidence, created)
                 VALUES (?1, 'item', ?2, 'related', 'item', ?3, '{}', 'manual', 1.0, 1)",
                [WS, &a, &chat],
            )?;
            Ok::<_, StoreError>(())
        });
        let views = store
            .read(|r| r.item_views().of(WS, &[a.clone(), b.clone(), c.clone()]))
            .unwrap();
        for task_id in [&a, &b, &c] {
            let expected = store.item_relations().list(WS, task_id).unwrap().len() as u32;
            let got = views
                .iter()
                .find(|v| v.id.as_str() == task_id)
                .unwrap()
                .relations_count;
            assert_eq!(got, expected, "relations_count mismatch for {task_id}");
        }

        // 7. upsert_link rejects non-task items (no orphan links).
        assert!(
            store
                .item_relations()
                .upsert_link(WS, &a, &chat, ItemRelationKind::Relates, "", "manual", None)
                .is_err()
        );

        // 8. detail_stamp tracks incoming `item_deps` changes and same-millisecond `links.props`/`source` updates.
        let stamp_of = |id: &str| -> u64 {
            store
                .read(|r| r.item_views().of(WS, &[id.to_owned()]))
                .unwrap()
                .into_iter()
                .next()
                .unwrap()
                .detail_stamp
        };
        let b_stamp_0 = stamp_of(&b);
        assert_eq!(
            store
                .item_relations()
                .add_blocks_checked(WS, &c, &b, "incoming dep", "structured")
                .unwrap(),
            AddBlocksOutcome::Added
        );
        let b_stamp_1 = stamp_of(&b);
        assert_ne!(
            b_stamp_0, b_stamp_1,
            "adding incoming dep C->B must change B detail_stamp"
        );
        assert!(store.deps().remove(&c, &b).unwrap());
        let b_stamp_2 = stamp_of(&b);
        assert_ne!(
            b_stamp_1, b_stamp_2,
            "removing incoming dep C->B must change B detail_stamp"
        );

        // Same-millisecond `links` props clear (preserving non-reason keys) & source change update both endpoints' detail_stamp.
        store
            .item_relations()
            .upsert_link(
                WS,
                &a,
                &c,
                ItemRelationKind::Relates,
                "initial",
                "manual",
                Some(serde_json::json!({"keep_flag": 42})),
            )
            .unwrap();
        store
            .write(|w| {
                w.conn.execute(
                    "UPDATE links SET created = 1000 WHERE workspace_id=?1 AND predicate='related' AND ((subject_id=?2 AND object_id=?3) OR (subject_id=?3 AND object_id=?2))",
                    [WS, &a, &c],
                )?;
                Ok::<_, StoreError>(())
            })
            .unwrap();
        let (a_rel_0, c_rel_0) = (stamp_of(&a), stamp_of(&c));
        let cleared = store
            .item_relations()
            .retype(
                WS,
                &a,
                &c,
                ItemRelationKind::Relates,
                ItemRelationKind::Relates,
                ItemRelationDirection::Outgoing,
                Some(""),
            )
            .unwrap();
        assert!(matches!(cleared, RetypeRelationOutcome::Retyped { .. }));
        // Force identical `created` timestamp to prove hash reflects `props`, not just `max(created)`.
        store
            .write(|w| {
                w.conn.execute(
                    "UPDATE links SET created = 1000 WHERE workspace_id=?1 AND predicate='related' AND ((subject_id=?2 AND object_id=?3) OR (subject_id=?3 AND object_id=?2))",
                    [WS, &a, &c],
                )?;
                Ok::<_, StoreError>(())
            })
            .unwrap();
        let raw_props: String = store
            .read_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT props FROM links WHERE workspace_id=?1 AND predicate='related' AND ((subject_id=?2 AND object_id=?3) OR (subject_id=?3 AND object_id=?2))",
                    [WS, &a, &c],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        let parsed: Value = serde_json::from_str(&raw_props).unwrap();
        assert!(
            parsed.get("reason").is_none(),
            "reason must be cleared: {raw_props}"
        );
        assert_eq!(
            parsed["keep_flag"], 42,
            "non-reason props must stay: {raw_props}"
        );
        let (a_rel_1, c_rel_1) = (stamp_of(&a), stamp_of(&c));
        assert_ne!(a_rel_0, a_rel_1);
        assert_ne!(c_rel_0, c_rel_1);
        // Repeating clear returns Noop.
        assert_eq!(
            store
                .item_relations()
                .retype(
                    WS,
                    &a,
                    &c,
                    ItemRelationKind::Relates,
                    ItemRelationKind::Relates,
                    ItemRelationDirection::Outgoing,
                    Some(""),
                )
                .unwrap(),
            RetypeRelationOutcome::Noop
        );

        // Clear earlier `a -> b` edge so `b -> a` does not trigger a cycle.
        assert!(store.deps().remove(&a, &b).unwrap());
        // Retyping a `manual` edge onto an existing `structured` `Blocks` edge preserves `structured` source.
        assert_eq!(
            store
                .item_relations()
                .add_blocks_checked(WS, &b, &a, "orig", "structured")
                .unwrap(),
            AddBlocksOutcome::Added
        );
        store
            .item_relations()
            .upsert_link(
                WS,
                &b,
                &a,
                ItemRelationKind::From,
                "updated",
                "manual",
                None,
            )
            .unwrap();
        let merged = store
            .item_relations()
            .retype(
                WS,
                &b,
                &a,
                ItemRelationKind::From,
                ItemRelationKind::Blocks,
                ItemRelationDirection::Outgoing,
                None,
            )
            .unwrap();
        assert!(matches!(merged, RetypeRelationOutcome::Retyped { .. }));
        let block_meta = store
            .item_relations()
            .list(WS, &b)
            .unwrap()
            .into_iter()
            .find(|r| r.item_id.as_str() == a && r.kind == ItemRelationKind::Blocks)
            .unwrap();
        assert_eq!(block_meta.source, "structured");
        assert_eq!(block_meta.reason.as_deref(), Some("updated"));

        // Cross-kind retype of a `manual` edge onto an existing `structured` `Relates` edge
        // preserves `structured` source, and canonical `(min, max)` single-row lookup/delete works from either order.
        let (lo_bc, hi_bc) = if b < c {
            (b.as_str(), c.as_str())
        } else {
            (c.as_str(), b.as_str())
        };
        assert_eq!(
            store
                .item_relations()
                .upsert_link(
                    WS,
                    hi_bc,
                    lo_bc,
                    ItemRelationKind::Relates,
                    "orig rel",
                    "structured",
                    None
                )
                .unwrap(),
            LinkUpsert::Inserted
        );
        let stored_bc: (String, String) = store
            .read_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT subject_id, object_id FROM links WHERE workspace_id=?1 AND predicate='related' AND ((subject_id=?2 AND object_id=?3) OR (subject_id=?3 AND object_id=?2))",
                    [WS, lo_bc, hi_bc],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(stored_bc, (lo_bc.to_owned(), hi_bc.to_owned()));
        assert_eq!(
            store
                .item_relations()
                .upsert_link(
                    WS,
                    hi_bc,
                    lo_bc,
                    ItemRelationKind::From,
                    "from manual",
                    "manual",
                    None
                )
                .unwrap(),
            LinkUpsert::Inserted
        );
        let merged_rel = store
            .item_relations()
            .retype(
                WS,
                hi_bc,
                lo_bc,
                ItemRelationKind::From,
                ItemRelationKind::Relates,
                ItemRelationDirection::Outgoing,
                None,
            )
            .unwrap();
        assert!(matches!(merged_rel, RetypeRelationOutcome::Retyped { .. }));
        let rel_meta = store
            .item_relations()
            .list(WS, hi_bc)
            .unwrap()
            .into_iter()
            .find(|r| r.item_id.as_str() == lo_bc && r.kind == ItemRelationKind::Relates)
            .unwrap();
        assert_eq!(rel_meta.source, "structured");
        assert_eq!(rel_meta.reason.as_deref(), Some("from manual"));
        assert!(
            store
                .item_relations()
                .remove_link(WS, hi_bc, lo_bc, ItemRelationKind::Relates)
                .unwrap()
        );
        assert!(
            !store
                .item_relations()
                .remove_link(WS, lo_bc, hi_bc, ItemRelationKind::Relates)
                .unwrap()
        );

        // 9. Closing item: adding/removing/retyping Blocks never leaves a stuck `waiting` row
        //    that would wedge `item_dependencies_completion_gate`.
        store.deps().remove(&b, &a).unwrap();
        store
            .write(|w| {
                // Drop waits armed during earlier active-phase subtests before testing closing.
                w.conn
                    .execute("DELETE FROM item_dependency_waits WHERE item_id=?1", [&c])?;
                w.conn.execute(
                    "UPDATE items SET phase='closing', acceptance=NULL WHERE id=?1",
                    [&c],
                )?;
                Ok::<_, StoreError>(())
            })
            .unwrap();
        assert!(store.dependency_waits().get(&c).unwrap().is_none());
        assert_eq!(
            store
                .item_relations()
                .add_blocks_checked(WS, &c, &a, "late dep while closing", "manual")
                .unwrap(),
            AddBlocksOutcome::Added
        );
        assert!(
            store.dependency_waits().get(&c).unwrap().is_none(),
            "rearm_in must not arm a waiting row while item is closing"
        );
        // Simulate a pre-existing waiting row during closing; removing last open dep clears it.
        let insert_waiting = |id: &str| {
            store
                .write(|w| {
                    w.conn.execute(
                        "INSERT INTO item_dependency_waits(item_id,cycle,session_id,resume,reason,state,created,updated,wait_owner,wait_started_at,wait_deadline,wait_on_timeout)
                         VALUES(?1,1,NULL,'workspace','','waiting',1,1,'system:dependencies',1,2,'escalate_to_owner')",
                        [id],
                    )?;
                    Ok::<_, StoreError>(())
                })
                .unwrap();
        };
        insert_waiting(&c);
        assert!(store.dependency_waits().get(&c).unwrap().is_some());
        assert!(store.deps().remove(&c, &a).unwrap());
        assert!(
            store.dependency_waits().get(&c).unwrap().is_none(),
            "removing last open dep on closing item must clear waiting row"
        );
        // Retyping the last open Blocks dep on a closing item also clears any pre-existing waiting row.
        assert_eq!(
            store
                .item_relations()
                .add_blocks_checked(WS, &c, &a, "retype while closing", "manual")
                .unwrap(),
            AddBlocksOutcome::Added
        );
        insert_waiting(&c);
        assert!(matches!(
            store
                .item_relations()
                .retype(
                    WS,
                    &c,
                    &a,
                    ItemRelationKind::Blocks,
                    ItemRelationKind::Relates,
                    ItemRelationDirection::Outgoing,
                    None,
                )
                .unwrap(),
            RetypeRelationOutcome::Retyped { .. }
        ));
        assert!(
            store.dependency_waits().get(&c).unwrap().is_none(),
            "retyping last open dep on closing item must clear waiting row"
        );
        // Completion gate allows transitioning `c` to closed(completed).
        store
            .write(|w| {
                lifecycle_write_in(
                    w,
                    &c,
                    &LifecycleWrite {
                        phase: ItemPhase::Closed,
                        cycle: 1,
                        delivery_revision: 1,
                        outcome: Some("completed".into()),
                        acceptance: None,
                        ..Default::default()
                    },
                )
            })
            .unwrap();
    }
}
