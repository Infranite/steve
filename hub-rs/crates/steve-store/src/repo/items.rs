//! Items with their goals, dependencies, timeline and artifacts.

use serde_json::{Map, Value};
use steve_types::{ItemPhase, ItemRelationKind};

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

    pub fn remove(&self, item: &str, dep: &str) -> Result<()> {
        self.0.write(|w| {
            let _ = dep_remove_in(w, item, dep)?;
            Ok(())
        })
    }
}

/// Removes a single blocking dependency `(item, dep)` inside the caller's write transaction,
/// emitting item update events for both endpoints when the row existed.
pub fn dep_remove_in(w: &mut crate::W<'_>, item: &str, dep: &str) -> Result<bool> {
    use crate::contract::Q;
    use sea_query::{Expr, ExprTrait, Query};

    let removed = w.exec(
        Query::delete()
            .from_table("item_deps")
            .and_where(Expr::col("item_id").eq(item))
            .and_where(Expr::col("dep_id").eq(dep)),
    )?;
    if removed > 0 {
        for target_id in [item, dep] {
            if let Some(ws) = w.one(
                Query::select()
                    .column("workspace_id")
                    .from("items")
                    .and_where(Expr::col("id").eq(target_id)),
                |r| r.get::<String>(0),
            )? {
                w.emit(steve_types::DomainEvent::from(
                    steve_types::WorkEvent::Item {
                        ws: ws.into(),
                        id: target_id.into(),
                    },
                ));
            }
        }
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

pub struct ItemRelations<'a>(&'a Store);

impl ItemRelations<'_> {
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
        let predicate = match kind {
            ItemRelationKind::Relates => "related",
            ItemRelationKind::From => "from",
            ItemRelationKind::Blocks => {
                return Err(crate::StoreError::Rejected(
                    "blocks relation uses item_deps".into(),
                ));
            }
        };
        let has_extra = matches!(&extra_props, Some(Value::Object(m)) if !m.is_empty());
        let mut props_map = match extra_props {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        };
        let reason = reason.trim();
        if !reason.is_empty() {
            props_map.insert("reason".into(), Value::String(reason.to_owned()));
        }
        let update_props = !reason.is_empty() || has_extra;
        let props_json = to_json(&Value::Object(props_map))?;
        let source = if source.trim().is_empty() {
            "manual"
        } else {
            source.trim()
        };
        let ts = now();

        self.0.write(|tx| {
            let (subj, obj) = if kind == ItemRelationKind::Relates && target < item {
                (target, item)
            } else {
                (item, target)
            };

            let existing: Option<(String, String)> = one(
                tx.conn,
                "SELECT props, source FROM links WHERE workspace_id = ?1 AND subject_type = 'item' AND subject_id = ?2 AND predicate = ?3 AND object_type = 'item' AND object_id = ?4",
                [ws, subj, predicate, obj],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let outcome = match existing {
                None => {
                    tx.conn.execute(
                        "INSERT INTO links (workspace_id, subject_type, subject_id, predicate, object_type, object_id, props, source, confidence, created)
                         VALUES (?1, 'item', ?2, ?3, 'item', ?4, ?5, ?6, 1.0, ?7)",
                        params![ws, subj, predicate, obj, props_json, source, ts],
                    )?;
                    LinkUpsert::Inserted
                }
                Some((old_props, old_source)) => {
                    let next_props = if update_props {
                        props_json.as_str()
                    } else {
                        old_props.as_str()
                    };
                    if next_props == old_props && source == old_source {
                        LinkUpsert::Unchanged
                    } else {
                        tx.conn.execute(
                            "UPDATE links SET props = ?5, source = ?6, created = ?7
                             WHERE workspace_id = ?1 AND subject_type = 'item' AND subject_id = ?2 AND predicate = ?3 AND object_type = 'item' AND object_id = ?4",
                            params![ws, subj, predicate, obj, next_props, source, ts],
                        )?;
                        LinkUpsert::Updated
                    }
                }
            };

            if outcome != LinkUpsert::Unchanged {
                tx.emit(steve_types::DomainEvent::from(
                    steve_types::WorkEvent::Item {
                        ws: ws.into(),
                        id: item.into(),
                    },
                ));
                if target != item {
                    tx.emit(steve_types::DomainEvent::from(
                        steve_types::WorkEvent::Item {
                            ws: ws.into(),
                            id: target.into(),
                        },
                    ));
                }
            }
            Ok(outcome)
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

/// Removes a non-blocking relation row (`Relates` or `From`) inside the caller's write transaction.
pub fn remove_link_in(
    tx: &mut crate::W<'_>,
    ws: &str,
    item: &str,
    target: &str,
    kind: ItemRelationKind,
) -> Result<bool> {
    use sea_query::{Expr, ExprTrait, Query};

    let predicate = match kind {
        ItemRelationKind::Relates => "related",
        ItemRelationKind::From => "from",
        ItemRelationKind::Blocks => {
            return Err(crate::StoreError::Rejected(
                "blocks relation uses item_deps".into(),
            ));
        }
    };
    let (subj, obj) = if kind == ItemRelationKind::Relates && target < item {
        (target, item)
    } else {
        (item, target)
    };
    let removed = tx.exec(
        Query::delete()
            .from_table("links")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("subject_type").eq("item"))
            .and_where(Expr::col("subject_id").eq(subj))
            .and_where(Expr::col("predicate").eq(predicate))
            .and_where(Expr::col("object_type").eq("item"))
            .and_where(Expr::col("object_id").eq(obj)),
    )?;
    if removed > 0 {
        tx.emit(steve_types::DomainEvent::from(
            steve_types::WorkEvent::Item {
                ws: ws.into(),
                id: item.into(),
            },
        ));
        if target != item {
            tx.emit(steve_types::DomainEvent::from(
                steve_types::WorkEvent::Item {
                    ws: ws.into(),
                    id: target.into(),
                },
            ));
        }
    }
    Ok(removed > 0)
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
            ws: ws.into(),
            id: id.into(),
        },
    ));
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
    use super::{LinkUpsert, NewItem, delete_deferred_supplements_in};
    use crate::{NewBot, NoPublisher, Store, WS};
    use steve_types::ItemRelationKind;

    #[test]
    fn relates_upsert_and_remove_use_canonical_order_and_clear_deferred_supplements() {
        let dir = tempfile::tempdir().unwrap();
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
            .unwrap()
            .unwrap();
        let kind_tag = store
            .tags()
            .kinds(WS)
            .unwrap()
            .into_iter()
            .find(|tag| tag.name == "feat")
            .unwrap()
            .id;
        let mk = |title: &str| {
            store
                .items()
                .create(
                    WS,
                    &NewItem {
                        title: title.into(),
                        goal: title.into(),
                        bot_id: bot.id.clone(),
                        project_id: None,
                        kind: None,
                        phase: None,
                        source: None,
                        parent: None,
                        tags: vec![kind_tag.clone()],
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
        };
        let a = mk("A");
        let b = mk("B");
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
}
