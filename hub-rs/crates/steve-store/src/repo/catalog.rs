//! Projects, tags, devices, links.

use super::Cached;
use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Sets, all, kinds, must, one, revision, to_json};
use crate::types::double;
use crate::{
    Device, Link, Project, Release, Result, Store, StoreConflict, StoreError, Tag, now, uid,
};

impl Store {
    pub fn projects(&self) -> Projects<'_> {
        Projects(self)
    }
    pub fn tags(&self) -> Tags<'_> {
        Tags(self)
    }
    pub fn devices(&self) -> Devices<'_> {
        Devices(self)
    }
    pub fn links(&self) -> Links<'_> {
        Links(self)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct NewProject {
    pub name: String,
    pub description: String,
    pub device_id: String,
    pub path: String,
    pub kind: String,
    pub worktree: bool,
    pub default_bot: Option<String>,
    pub release: Option<Release>,
    #[serde(default)]
    pub remote_url: Option<String>,
    #[serde(default)]
    pub default_branch: Option<String>,
    #[serde(default)]
    pub build_artifact_paths: Vec<String>,
    #[serde(default)]
    pub review_skill_id: Option<String>,
    #[serde(default)]
    pub pre_merge_checks: Vec<steve_types::PreMergeCheckRule>,
}

/// Fields of a project that may change; nullable columns use `Some(None)` for "set to null".
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ProjectPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<bool>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_bot: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub release: Option<Option<Release>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_artifact_paths: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub remote_url: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_branch: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub review_skill_id: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_merge_checks: Option<Vec<steve_types::PreMergeCheckRule>>,
}

pub struct Projects<'a>(&'a Store);

const PROJECT: &str = "SELECT * FROM projects WHERE id = ?";

impl Projects<'_> {
    /// Archived or not, ordered by name.
    pub fn list(&self, ws: &str, archived: bool) -> Result<Vec<Project>> {
        self.0.read_conn(|c| {
            all(
                c,
                "SELECT * FROM projects WHERE workspace_id = ? AND archived = ? ORDER BY name",
                params![ws, archived as i64],
                Project::from_row,
            )
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<Project>> {
        self.0
            .read_conn(|c| one(c, PROJECT, [id], Project::from_row))
    }

    pub fn by_path(&self, ws: &str, path: &str) -> Result<Option<Project>> {
        self.0.read_conn(|c| {
            one(
                c,
                "SELECT * FROM projects WHERE workspace_id = ? AND path = ?",
                [ws, path],
                Project::from_row,
            )
        })
    }

    pub fn create(&self, ws: &str, p: &NewProject) -> Result<Project> {
        self.0.write_conn(|w| {
            let (id, t) = (uid("prj"), now());
            let release = p.release.as_ref().map(to_json).transpose()?;
            let remote_url = p
                .remote_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let default_branch = p
                .default_branch
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let build_artifact_paths = to_json(&p.build_artifact_paths)?;
            let review_skill_id = p
                .review_skill_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let pre_merge_checks = to_json(&p.pre_merge_checks)?;
            let transaction = w.tx()?;
            let tx = transaction.connection();
            tx.run(
                "INSERT INTO projects (id, workspace_id, name, description, device_id, path, kind, worktree, default_bot, release, remote_url, default_branch, build_artifact_paths, review_skill_id, pre_merge_checks, created, updated) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![id, ws, p.name, p.description, p.device_id, p.path, p.kind, p.worktree as i64, p.default_bot, release, remote_url, default_branch, build_artifact_paths, review_skill_id, pre_merge_checks, t, t],
            )?;
            if !p.path.is_empty()
                && let Some(node_id) = crate::types::project_checkout_node(&p.device_id)
            {
                tx.run(
                    "INSERT INTO project_node_bindings (project_id, workspace_id, node_id, status, mode, path, access_status, created, updated) VALUES (?, ?, ?, 'active', 'directory', ?, 'unknown', ?, ?)",
                    params![id, ws, node_id, p.path.as_str(), t, t],
                )?;
            }
            let created = must(one(&tx, PROJECT, [&id], Project::from_row)?)?;
            transaction.commit()?;
            w.publish(steve_types::DomainEvent::from(
                steve_types::ConfigEvent::Project {
                    ws: ws.into(),
                    id: id.into(),
                },
            ));
            Ok(created)
        })
    }

    /// Fails with `没有这个项目` if the id is unknown. Always records a revision with the patch.
    pub fn patch(&self, id: &str, p: &ProjectPatch, author: &str) -> Result<Project> {
        self.0.write(|w| {
            let (cur, updated, cleared_node_id) = self.0.write_conn(|wc| {
                let transaction = wc.tx()?;
                let tx = transaction.connection();
                let cur = one(tx, PROJECT, [id], Project::from_row)?
                    .ok_or(StoreError::NotFound("没有这个项目"))?;
                let release = match &p.release {
                    None => None,
                    Some(None) => Some(None),
                    Some(Some(r)) => Some(Some(to_json(r)?)),
                };
                let trimmed_opt = |v: &Option<Option<String>>| -> Option<Option<String>> {
                    v.as_ref().map(|inner| {
                        inner
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    })
                };
                let remote_url = trimmed_opt(&p.remote_url);
                let default_branch = trimmed_opt(&p.default_branch);
                let build_artifact_paths = p.build_artifact_paths.as_ref().map(to_json).transpose()?;
                let review_skill_id = trimmed_opt(&p.review_skill_id);
                let pre_merge_checks = p.pre_merge_checks.as_ref().map(to_json).transpose()?;
                let mut s = Sets::default();
                s.val("name", p.name.clone())
                    .val("description", p.description.clone())
                    .val("device_id", p.device_id.clone())
                    .val("path", p.path.clone())
                    .val("kind", p.kind.clone())
                    .val("worktree", p.worktree)
                    .null("default_bot", p.default_bot.clone())
                    .null("release", release)
                    .val("build_artifact_paths", build_artifact_paths)
                    .val("archived", p.archived)
                    .null("remote_url", remote_url)
                    .null("default_branch", default_branch)
                    .null("review_skill_id", review_skill_id)
                    .val("pre_merge_checks", pre_merge_checks);
                let ts = now();
                let mut cleared_node_id: Option<String> = None;
                if !s.is_empty() {
                    tx.run(
                        &format!("UPDATE projects SET {}, updated = ? WHERE id = ?", s.sql()),
                        rusqlite::params_from_iter(s.params([ts.into(), id.to_string().into()])),
                    )?;
                    if let Some(new_path) = p.path.as_deref()
                        && let Some(node_id) = crate::types::project_checkout_node(
                            p.device_id.as_deref().unwrap_or(&cur.device_id),
                        )
                    {
                        if new_path.is_empty() {
                            tx.run(
                                "DELETE FROM project_node_bindings WHERE project_id = ? AND node_id = ? AND mode = 'directory'",
                                params![id, node_id],
                            )?;
                            cleared_node_id = Some(node_id.to_owned());
                        } else {
                            tx.run(
                                "UPDATE project_node_bindings SET path = ?, updated = ? WHERE project_id = ? AND node_id = ? AND mode = 'directory'",
                                params![new_path, ts, id, node_id],
                            )?;
                        }
                    }
                }
                revision(tx, &cur.workspace_id, "project", id, 0, p, author)?;
                let updated = must(one(tx, PROJECT, [id], Project::from_row)?)?;
                transaction.commit()?;
                Ok::<_, StoreError>((cur, updated, cleared_node_id))
            })?;
            if let Some(node_id) = cleared_node_id.as_deref() {
                crate::contract::projects::supersede_binding_decisions(
                    w,
                    &cur.workspace_id,
                    id,
                    node_id,
                    None,
                    "project_path_cleared",
                    Some(author),
                )?;
            }
            if !cur.archived && p.archived == Some(true) {
                crate::contract::projects::close_archived_project_decisions(
                    w,
                    &cur.workspace_id,
                    id,
                    Some(author),
                )?;
            }
            w.emit(steve_types::ConfigEvent::Project {
                ws: cur.workspace_id.into(),
                id: id.into(),
            });
            Ok(updated)
        })
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct NewTag {
    pub name: String,
    pub cat: String,
    pub description: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct TagPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cat: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

pub struct Tags<'a>(&'a Store);

const TAG: &str = "SELECT * FROM tags WHERE id = ?";
const TAG_BY_NAME: &str = "SELECT * FROM tags WHERE workspace_id = ? AND name = ?";
/// An item's tag ids, its category first, the rest as they were added.
pub(crate) const ITEM_TAGS: &str = "SELECT it.tag_id FROM item_tags it LEFT JOIN tags t ON t.id = it.tag_id WHERE it.item_id = ? ORDER BY coalesce(t.cat = 'kind', 0) DESC, it.rowid";

fn not_a_kind() -> StoreError {
    StoreError::TypedConflict(StoreConflict::TagNotAKind {
        cat: kinds::KIND_CAT.into(),
        names: kinds::names(),
    })
}

/// Writes an item's tags as given (already [`kinds::checked`]).
pub(crate) fn put_item_tags(c: &rusqlite::Connection, item: &str, ids: &[String]) -> Result<()> {
    c.run("DELETE FROM item_tags WHERE item_id = ?", [item])?;
    for t in ids {
        c.run(
            "INSERT OR IGNORE INTO item_tags (item_id, tag_id) VALUES (?, ?)",
            [item, t],
        )?;
    }
    Ok(())
}

fn unlink_items(tx: &rusqlite::Connection, tag: &str) -> Result<Vec<(String, String)>> {
    all(
        tx,
        "DELETE FROM item_tags WHERE tag_id=? RETURNING item_id,
        (SELECT workspace_id FROM items WHERE id=item_tags.item_id)",
        [tag],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    )
}

impl Tags<'_> {
    pub fn list(&self, ws: &str) -> Result<Vec<Tag>> {
        self.0.read_conn(|c| {
            all(
                c,
                "SELECT * FROM tags WHERE workspace_id = ? ORDER BY cat, name",
                [ws],
                Tag::from_row,
            )
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<Tag>> {
        self.0.read_conn(|c| one(c, TAG, [id], Tag::from_row))
    }

    pub fn by_name(&self, ws: &str, name: &str) -> Result<Option<Tag>> {
        self.0
            .read_conn(|c| one(c, TAG_BY_NAME, [ws, name], Tag::from_row))
    }

    /// The six item categories of `ws` (seeded on first use), in [`kinds::KINDS`] order.
    pub fn kinds(&self, ws: &str) -> Result<Vec<Tag>> {
        self.0.write_conn(|w| kinds::ensure(w, ws))
    }

    /// Returns the existing tag of that name unchanged (and without an event) if there is one.
    /// [`kinds::KIND_CAT`] holds only the six categories.
    pub fn create(&self, ws: &str, p: &NewTag, by: &str) -> Result<Tag> {
        self.0.write_conn(|w| {
            kinds::ensure(w, ws)?;
            if let Some(ex) = one(w.c, TAG_BY_NAME, [ws, &p.name], Tag::from_row)? {
                return Ok(ex);
            }
            if p.cat == kinds::KIND_CAT {
                return Err(not_a_kind());
            }
            let id = uid("tag");
            w.c.run(
                "INSERT INTO tags (id, workspace_id, name, cat, description, created_by, created) VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![id, ws, p.name, p.cat, p.description, by, now()],
            )?;
            w.publish(steve_types::DomainEvent::from(
                steve_types::ConfigEvent::Tag {
                    ws: ws.into(),
                    id: id.clone().into(),
                },
            ));
            must(one(w.c, TAG, [&id], Tag::from_row)?)
        })
    }

    /// A category keeps its name and category (its description may change); no other tag joins them.
    pub fn patch(&self, id: &str, p: &TagPatch) -> Result<Option<Tag>> {
        self.0.write_conn(|w| {
            if let Some(t) = one(w.c, TAG, [id], Tag::from_row)? {
                let kind = kinds::is_kind_tag(w.c, id)?;
                if kind && p.name.as_ref().is_some_and(|n| *n != t.name) {
                    return Err(StoreError::TypedConflict(StoreConflict::TagKindRename));
                }
                if kind && p.cat.as_ref().is_some_and(|c| c != kinds::KIND_CAT) {
                    return Err(StoreError::TypedConflict(
                        StoreConflict::TagKindRecategorize,
                    ));
                }
                if !kind && t.cat != kinds::KIND_CAT && p.cat.as_deref() == Some(kinds::KIND_CAT) {
                    return Err(not_a_kind());
                }
                if !kind && p.name.as_deref().is_some_and(kinds::is_kind) {
                    return Err(StoreError::TypedConflict(StoreConflict::TagKindName {
                        name: p.name.as_deref().unwrap_or_default().to_string(),
                    }));
                }
            }
            let mut s = Sets::default();
            s.val("name", p.name.clone())
                .val("cat", p.cat.clone())
                .val("description", p.description.clone());
            if !s.is_empty() {
                w.c.run(
                    &format!("UPDATE tags SET {} WHERE id = ?", s.sql()),
                    rusqlite::params_from_iter(s.params([id.to_string().into()])),
                )?;
            }
            if let Some(ws) = crate::repo::one(
                w.c,
                "SELECT workspace_id FROM tags WHERE id = ?",
                [id],
                |r| r.get::<_, String>(0),
            )? {
                w.publish(steve_types::DomainEvent::from(
                    steve_types::ConfigEvent::Tag {
                        ws: ws.into(),
                        id: id.into(),
                    },
                ));
            }
            one(w.c, TAG, [id], Tag::from_row)
        })
    }

    /// A category is never removed: items would be left without one.
    pub fn remove(&self, id: &str) -> Result<()> {
        self.0.write_conn(|w| {
            if kinds::is_kind_tag(w.c, id)? {
                return Err(StoreError::TypedConflict(StoreConflict::TagKindDelete));
            }
            let transaction = w.tx()?;
            let tx = transaction.connection();
            let ws = one(
                tx,
                "SELECT workspace_id FROM tags WHERE id = ?",
                [id],
                |r| r.get::<_, String>(0),
            )?;
            let items = unlink_items(&tx, id)?;
            // migration 4: tags on contacts, teams, … reference the tag too
            tx.run("DELETE FROM entity_tags WHERE tag_id = ?", [id])?;
            tx.run("DELETE FROM tags WHERE id = ?", [id])?;
            transaction.commit()?;
            for (id, ws) in items {
                w.publish(steve_types::DomainEvent::from(
                    steve_types::WorkEvent::Item {
                        id: id.into(),
                        ws: ws.into(),
                    },
                ));
            }
            if let Some(ws) = ws {
                w.publish(steve_types::DomainEvent::from(
                    steve_types::ConfigEvent::Tag {
                        ws: ws.into(),
                        id: id.into(),
                    },
                ));
            }

            Ok(())
        })
    }

    /// Moves every use of `from` (items and, since migration 4, other objects) onto `into`, then deletes `from`.
    /// Categories take no part: merging could leave an item with none or with two.
    pub fn merge(&self, from: &str, into: &str) -> Result<()> {
        self.0.write_conn(|w| {
            if kinds::is_kind_tag(w.c, from)? || kinds::is_kind_tag(w.c, into)? {
                return Err(StoreError::TypedConflict(StoreConflict::TagKindMerge));
            }
            let transaction = w.tx()?;
            let tx = transaction.connection();
            tx.run("INSERT OR IGNORE INTO item_tags (item_id, tag_id) SELECT item_id, ? FROM item_tags WHERE tag_id = ?", [into, from])?;
            let items = unlink_items(&tx, from)?;
            tx.run("INSERT OR IGNORE INTO entity_tags (workspace_id, tag_id, object_type, object_id, created) SELECT workspace_id, ?, object_type, object_id, created FROM entity_tags WHERE tag_id = ?", [into, from])?;
            tx.run("DELETE FROM entity_tags WHERE tag_id = ?", [from])?;
            tx.run("DELETE FROM tags WHERE id = ?", [from])?;
            transaction.commit()?;
            for (id, ws) in items {
                w.publish(steve_types::DomainEvent::from(steve_types::WorkEvent::Item {
                    id: id.into(),
                    ws: ws.into(),
                }));
            }
            if let Some(ws) = crate::repo::one(
                w.c,
                "SELECT workspace_id FROM tags WHERE id = ?",
                [into],
                |r| r.get::<_, String>(0),
            )? {
                w.publish(steve_types::DomainEvent::from(
                    steve_types::ConfigEvent::Tag {
                        ws: ws.into(),
                        id: into.into(),
                    },
                ));
            }
            Ok(())
        })
    }

    /// Items per tag (0 for unused tags) in the workspace.
    pub fn uses(&self, ws: &str) -> Result<BTreeMap<String, i64>> {
        self.0.read_conn(|c| {
            let rows: Vec<(String, i64)> = all(
                c,
                "SELECT t.id, count(it.item_id) n FROM tags t LEFT JOIN item_tags it ON it.tag_id = t.id WHERE t.workspace_id = ? GROUP BY t.id",
                [ws],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok(rows.into_iter().collect())
        })
    }

    /// The item's tag ids, its category first.
    pub fn of_item(&self, item: &str) -> Result<Vec<String>> {
        self.0
            .read_conn(|c| all(c, ITEM_TAGS, [item], |r| r.get(0)))
    }

    /// Replaces the item's tags; publishes `item`. A task item's set may hold at most one category
    /// ([`kinds::checked`]: `Conflict` if several, nothing written); ids of other workspaces are dropped.
    /// Returns the ids kept, the category (if any) first.
    pub fn set_item(&self, item: &str, ids: &[String]) -> Result<Vec<String>> {
        self.0.write_conn(|w| {
            let (ws, kind): (String, String) =
                w.c.row(
                    "SELECT workspace_id, kind FROM items WHERE id = ?",
                    [item],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .ok_or(StoreError::NotFound("没有这个事项"))?;
            let ids = if kind == "task" {
                kinds::ensure(w, &ws)?;
                kinds::checked(w.c, &ws, ids)?
            } else {
                ids.to_vec()
            };
            let transaction = w.tx()?;
            let tx = transaction.connection();
            put_item_tags(tx, item, &ids)?;
            transaction.commit()?;
            w.publish(steve_types::DomainEvent::from(
                steve_types::WorkEvent::Item {
                    ws: ws.into(),
                    id: item.into(),
                },
            ));
            Ok(ids)
        })
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub roles: Vec<String>,
    pub os: String,
    pub version: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct DevicePatch {
    #[serde(default)]
    pub revision: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_sessions: Option<i64>,
}

/// The Hub registers itself; paired nodes come later.
pub struct Devices<'a>(&'a Store);

impl Devices<'_> {
    pub fn list(&self) -> Result<Vec<Device>> {
        self.0.read_conn(|c| {
            all(
                c,
                "SELECT * FROM devices ORDER BY created",
                [],
                Device::from_row,
            )
        })
    }

    /// Inserts, or refreshes os/version/seen (name and roles of a known device stay). No event.
    pub fn upsert(&self, d: &DeviceInfo) -> Result<()> {
        self.0.write_conn(|w| {
            w.c.run(
                "INSERT INTO devices (id, name, roles, os, version, status, seen, created) VALUES (?, ?, ?, ?, ?, 'active', ?, ?) ON CONFLICT(id) DO UPDATE SET os = excluded.os, version = excluded.version, seen = excluded.seen",
                params![d.id, d.name, to_json(&d.roles)?, d.os, d.version, now(), now()],
            )?;
            Ok(())
        })
    }

    pub fn patch(&self, id: &str, p: &DevicePatch) -> Result<()> {
        // Internal callers may omit revision, but may never bypass the supported range.
        if p.max_sessions.is_some_and(|n| !(1..=256).contains(&n)) {
            return Err(StoreError::Conflict(
                "device_max_sessions_out_of_range_1_256".into(),
            ));
        }
        self.0.write(|_| {
            self.0.write_conn(|w| {
                let current: i64 =
                    w.c.query_row("SELECT revision FROM devices WHERE id=?", [id], |r| {
                        r.get(0)
                    })?;
                if p.revision.is_some_and(|r| r != current) {
                    return Err(StoreError::Conflict("device_revision_conflict".into()));
                }
                let mut s = Sets::default();
                s.val("revision", Some(current + 1))
                    .val("name", p.name.clone())
                    .val("status", p.status.clone())
                    .val("max_sessions", p.max_sessions);
                if !s.is_empty() {
                    w.c.run(
                        &format!(
                            "UPDATE devices SET {} WHERE id = ? AND revision = ?",
                            s.sql()
                        ),
                        rusqlite::params_from_iter(
                            s.params([id.to_string().into(), current.into()]),
                        ),
                    )?;
                    if w.c.changes() != 1 {
                        return Err(StoreError::Conflict("device_revision_conflict".into()));
                    }
                }
                w.publish(steve_types::DomainEvent::from(
                    steve_types::DevicesEvent::Device { id: id.into() },
                ));
                Ok(())
            })
        })
    }
}

/// Semantic many-to-many relations with a source.
pub struct Links<'a>(&'a Store);

impl Links<'_> {
    /// `subject`/`object` are `(type, id)`. Returns whether a new link was inserted. No event.
    pub fn add(
        &self,
        ws: &str,
        subject: (&str, &str),
        predicate: &str,
        object: (&str, &str),
        source: &str,
        props: &Value,
    ) -> Result<bool> {
        self.0.write_conn(|w| {
            let n = w.c.run(
                "INSERT OR IGNORE INTO links (workspace_id, subject_type, subject_id, predicate, object_type, object_id, props, source, created) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![ws, subject.0, subject.1, predicate, object.0, object.1, to_json(props)?, source, now()],
            )?;
            Ok(n > 0)
        })
    }

    pub fn from(&self, ws: &str, kind: &str, id: &str) -> Result<Vec<Link>> {
        self.0.read_conn(|c| {
            all(c, "SELECT * FROM links WHERE workspace_id = ? AND subject_type = ? AND subject_id = ?", [ws, kind, id], Link::from_row)
        })
    }
}
