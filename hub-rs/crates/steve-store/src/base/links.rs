//! Generic semantic links (`links`, migration 1) inside a transaction: the relations
//! (`works_at`, `reports_to`, `raised_by`, `related`, …) and the other modules' `from` links.
//! A link is unique per (workspace, subject, predicate, object).

use crate::repo::Cached;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::ObjRef;
use crate::repo::to_json;
use crate::{Link, Result, W, now};

/// The primary key of a link, recorded in `merges.moved` so a split can move it back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkKey {
    pub subject: ObjRef,
    pub predicate: String,
    pub object: ObjRef,
}

/// A link to write. `confidence < 1` marks an inference (“Steve 推断”).
#[derive(Debug, Clone)]
pub struct NewLink {
    pub subject: ObjRef,
    pub predicate: String,
    pub object: ObjRef,
    pub props: Value,
    pub source: String,
    pub confidence: f64,
}

impl NewLink {
    pub fn new(subject: ObjRef, predicate: &str, object: ObjRef, source: &str) -> Self {
        Self {
            subject,
            predicate: predicate.into(),
            object,
            props: Value::Object(Map::new()),
            source: source.into(),
            confidence: 1.0,
        }
    }
}

/// Inserts unless the same link exists; returns whether a row was inserted.
pub fn add(tx: &mut W<'_>, ws: &str, l: &NewLink) -> Result<bool> {
    Ok(tx.conn.prepare_cached(
        "INSERT OR IGNORE INTO links (workspace_id, subject_type, subject_id, predicate, object_type, object_id, props, source, confidence, created) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )?
    .execute(params![
        ws,
        l.subject.kind,
        l.subject.id,
        l.predicate,
        l.object.kind,
        l.object.id,
        to_json(&l.props)?,
        l.source,
        l.confidence,
        now()
    ])? > 0)
}

/// One link by key.
pub fn get(c: &Connection, ws: &str, k: &LinkKey) -> Result<Option<Link>> {
    let r = c
        .prepare_cached(
            "SELECT * FROM links WHERE workspace_id = ? AND subject_type = ? AND subject_id = ? AND predicate = ? AND object_type = ? AND object_id = ?",
        )?
        .query_row(
            params![ws, k.subject.kind, k.subject.id, k.predicate, k.object.kind, k.object.id],
            Link::from_row,
        );
    match r {
        Ok(l) => Ok(Some(l)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Replaces the props of a link; returns whether it exists.
pub fn set_props(tx: &mut W<'_>, ws: &str, k: &LinkKey, props: &Value) -> Result<bool> {
    Ok(tx.conn.run(
        "UPDATE links SET props = ? WHERE workspace_id = ? AND subject_type = ? AND subject_id = ? AND predicate = ? AND object_type = ? AND object_id = ?",
        params![to_json(props)?, ws, k.subject.kind, k.subject.id, k.predicate, k.object.kind, k.object.id],
    )? > 0)
}

/// Deletes a link; returns whether it existed.
pub fn remove(tx: &mut W<'_>, ws: &str, k: &LinkKey) -> Result<bool> {
    Ok(tx.conn.run(
        "DELETE FROM links WHERE workspace_id = ? AND subject_type = ? AND subject_id = ? AND predicate = ? AND object_type = ? AND object_id = ?",
        params![ws, k.subject.kind, k.subject.id, k.predicate, k.object.kind, k.object.id],
    )? > 0)
}

/// Links whose subject is `subject`, optionally with one predicate.
pub fn from(
    c: &Connection,
    ws: &str,
    subject: &ObjRef,
    predicate: Option<&str>,
) -> Result<Vec<Link>> {
    let mut st = c.prepare_cached(
        "SELECT * FROM links WHERE workspace_id = ? AND subject_type = ? AND subject_id = ? AND (?4 IS NULL OR predicate = ?4) ORDER BY created, predicate, object_type, object_id",
    )?;
    let rows = st.query_map(
        params![ws, subject.kind, subject.id, predicate],
        Link::from_row,
    )?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Links whose object is `object` (uses the `links_object` index), optionally with one predicate.
pub fn to(c: &Connection, ws: &str, object: &ObjRef, predicate: Option<&str>) -> Result<Vec<Link>> {
    let mut st = c.prepare_cached(
        "SELECT * FROM links WHERE workspace_id = ? AND object_type = ? AND object_id = ? AND (?4 IS NULL OR predicate = ?4) ORDER BY created, predicate, subject_type, subject_id",
    )?;
    let rows = st.query_map(
        params![ws, object.kind, object.id, predicate],
        Link::from_row,
    )?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// A link moved by [`retarget`]: its key before and after. Stored in `merges.moved` so [`restore`] can
/// undo exactly this move on a split.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MovedLink {
    pub before: LinkKey,
    pub after: LinkKey,
}

fn insert_as(tx: &mut W<'_>, ws: &str, k: &LinkKey, l: &Link) -> Result<bool> {
    Ok(tx.conn.run(
        "INSERT OR IGNORE INTO links (workspace_id, subject_type, subject_id, predicate, object_type, object_id, props, source, confidence, created) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![ws, k.subject.kind, k.subject.id, k.predicate, k.object.kind, k.object.id, to_json(&l.props)?, l.source, l.confidence, l.created],
    )? > 0)
}

/// Moves every link where `from_ref` is either end over to `into_ref` (merging): insert-or-ignore
/// the rewritten row (props, source, confidence and time kept), then delete the old one. Links that
/// already existed on `into_ref` are dropped from `from_ref` and not listed (a split cannot bring them back).
pub fn retarget(
    tx: &mut W<'_>,
    ws: &str,
    from_ref: &ObjRef,
    into_ref: &ObjRef,
) -> Result<Vec<MovedLink>> {
    let mut rows = self::from(tx.conn, ws, from_ref, None)?;
    rows.extend(to(tx.conn, ws, from_ref, None)?);
    let mut moved = Vec::new();
    for l in rows {
        let before = LinkKey {
            subject: ObjRef::new(&l.subject_type, &l.subject_id),
            predicate: l.predicate.clone(),
            object: ObjRef::new(&l.object_type, &l.object_id),
        };
        if !remove(tx, ws, &before)? {
            continue; // a link between from_ref and itself, already handled from the other end
        }
        let swap = |r: &ObjRef| {
            if r == from_ref {
                into_ref.clone()
            } else {
                r.clone()
            }
        };
        let after = LinkKey {
            subject: swap(&before.subject),
            predicate: before.predicate.clone(),
            object: swap(&before.object),
        };
        if insert_as(tx, ws, &after, &l)? {
            moved.push(MovedLink { before, after });
        }
    }
    Ok(moved)
}

/// Undoes [`retarget`] for the given moves whose `after` row still exists (splitting a merge).
/// Returns how many were moved back.
pub fn restore(tx: &mut W<'_>, ws: &str, moved: &[MovedLink]) -> Result<usize> {
    let mut n = 0;
    for m in moved {
        let Some(l) = get(tx.conn, ws, &m.after)? else {
            continue;
        };
        remove(tx, ws, &m.after)?;
        if insert_as(tx, ws, &m.before, &l)? {
            n += 1;
        }
    }
    Ok(n)
}

/// Semantic links within a read snapshot or write transaction.
pub struct Links<'a, C>(pub &'a mut C);

use crate::Read;
use crate::contract::Json;
use sea_query::{Expr, ExprTrait, OnConflict, Order, Query};

const KEY: [&str; 6] = [
    "workspace_id",
    "subject_type",
    "subject_id",
    "predicate",
    "object_type",
    "object_id",
];

fn key_filter(ws: &str, key: &LinkKey) -> Expr {
    Expr::col("workspace_id")
        .eq(ws)
        .and(Expr::col("subject_type").eq(key.subject.kind.as_str()))
        .and(Expr::col("subject_id").eq(key.subject.id.as_str()))
        .and(Expr::col("predicate").eq(key.predicate.as_str()))
        .and(Expr::col("object_type").eq(key.object.kind.as_str()))
        .and(Expr::col("object_id").eq(key.object.id.as_str()))
}

impl<C: Read> Links<'_, C> {
    /// Subjects of links to a bounded batch of objects, keyed by object id.
    pub fn sources<'a>(
        &mut self,
        ws: &str,
        subject_kind: &str,
        predicate: &str,
        object_kind: &str,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<Vec<(String, String, i64)>> {
        self.0.all(
            Query::select()
                .columns(["object_id", "subject_id", "created"])
                .from("links")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("subject_type").eq(subject_kind))
                .and_where(Expr::col("predicate").eq(predicate))
                .and_where(Expr::col("object_type").eq(object_kind))
                .and_where(Expr::col("object_id").is_in(ids))
                .order_by("subject_id", Order::Asc),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
    }

    pub fn destinations(
        &mut self,
        ws: &str,
        subject: &ObjRef,
        predicate: &str,
        kind: &str,
    ) -> Result<Vec<String>> {
        let tie = self.0.db().dialect().insertion_order(None);
        self.0.all(
            Query::select()
                .column("object_id")
                .from("links")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("subject_type").eq(subject.kind.as_str()))
                .and_where(Expr::col("subject_id").eq(subject.id.as_str()))
                .and_where(Expr::col("predicate").eq(predicate))
                .and_where(Expr::col("object_type").eq(kind))
                .order_by("created", Order::Asc)
                .order_by_expr(tie, Order::Asc),
            |row| row.get(0),
        )
    }

    pub fn item_links_to(
        &mut self,
        ws: &str,
        parties: &[String],
        roles: &[&str],
    ) -> Result<Vec<Link>> {
        if parties.is_empty() || roles.is_empty() {
            return Ok(Vec::new());
        }
        self.0.all(
            Query::select()
                .from("links")
                .columns(KEY)
                .columns(["props", "source", "confidence", "created"])
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("subject_type").eq("item"))
                .and_where(Expr::col("object_type").eq("party"))
                .and_where(Expr::col("predicate").is_in(roles.iter().copied()))
                .and_where(Expr::col("object_id").is_in(parties.iter().map(String::as_str)))
                .order_by("created", Order::Desc)
                .order_by("subject_id", Order::Asc)
                .order_by("predicate", Order::Asc),
            decode_link,
        )
    }

    pub fn get(&mut self, ws: &str, key: &LinkKey) -> Result<Option<Link>> {
        self.0.one(
            Query::select()
                .from("links")
                .columns(KEY)
                .columns(["props", "source", "confidence", "created"])
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("subject_type").eq(&key.subject.kind))
                .and_where(Expr::col("subject_id").eq(&key.subject.id))
                .and_where(Expr::col("predicate").eq(&key.predicate))
                .and_where(Expr::col("object_type").eq(&key.object.kind))
                .and_where(Expr::col("object_id").eq(&key.object.id)),
            decode_link,
        )
    }

    pub fn from(&mut self, ws: &str, subject: &ObjRef, pred: Option<&str>) -> Result<Vec<Link>> {
        self.list(ws, subject, pred, true)
    }

    pub fn to(&mut self, ws: &str, object: &ObjRef, pred: Option<&str>) -> Result<Vec<Link>> {
        self.list(ws, object, pred, false)
    }

    fn list(
        &mut self,
        ws: &str,
        endpoint: &ObjRef,
        pred: Option<&str>,
        from: bool,
    ) -> Result<Vec<Link>> {
        let ((kind, id), (other_kind, other_id)) = if from {
            (("subject_type", "subject_id"), ("object_type", "object_id"))
        } else {
            (("object_type", "object_id"), ("subject_type", "subject_id"))
        };
        let mut query = Query::select();
        query
            .from("links")
            .columns(KEY)
            .columns(["props", "source", "confidence", "created"])
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col(kind).eq(endpoint.kind.as_str()))
            .and_where(Expr::col(id).eq(endpoint.id.as_str()))
            .order_by("created", Order::Asc)
            .order_by("predicate", Order::Asc)
            .order_by(other_kind, Order::Asc)
            .order_by(other_id, Order::Asc);
        if let Some(pred) = pred {
            query.and_where(Expr::col("predicate").eq(pred));
        }
        self.0.all(&query, decode_link)
    }
}

fn decode_link(r: &crate::contract::Row<'_>) -> Result<Link> {
    Ok(Link {
        workspace_id: r.get(0)?,
        subject_type: r.get(1)?,
        subject_id: r.get(2)?,
        predicate: r.get(3)?,
        object_type: r.get(4)?,
        object_id: r.get(5)?,
        props: r.get::<Json<_>>(6)?.0,
        source: r.get(7)?,
        confidence: r.get(8)?,
        created: r.get(9)?,
    })
}

impl Links<'_, W<'_>> {
    pub fn add(&mut self, ws: &str, row: &NewLink) -> Result<bool> {
        self.insert(
            ws,
            &row.subject,
            &row.predicate,
            &row.object,
            &row.props,
            &row.source,
            row.confidence,
            now(),
        )
    }

    fn insert(
        &mut self,
        ws: &str,
        subject: &ObjRef,
        predicate: &str,
        object: &ObjRef,
        props: &Value,
        source: &str,
        confidence: f64,
        created: i64,
    ) -> Result<bool> {
        let inserted = self.0.exec(
            Query::insert()
                .into_table("links")
                .columns(
                    KEY.into_iter()
                        .chain(["props", "source", "confidence", "created"]),
                )
                .values_panic([
                    ws.into(),
                    subject.kind.as_str().into(),
                    subject.id.as_str().into(),
                    predicate.into(),
                    object.kind.as_str().into(),
                    object.id.as_str().into(),
                    props.to_string().into(),
                    source.into(),
                    confidence.into(),
                    created.into(),
                ])
                .on_conflict(OnConflict::columns(KEY).do_nothing().to_owned()),
        )? != 0;
        if inserted
            && subject.kind == "item"
            && predicate == crate::github::ANALYSIS_RESULT_PREDICATE
        {
            self.0.emit(steve_types::DomainEvent::from(
                steve_types::WorkEvent::Item {
                    ws: ws.into(),
                    id: subject.id.as_str().into(),
                },
            ));
        }
        Ok(inserted)
    }

    pub fn set_props(&mut self, ws: &str, key: &LinkKey, props: &Value) -> Result<bool> {
        Ok(self.0.exec(
            Query::update()
                .table("links")
                .value("props", props.to_string())
                .and_where(key_filter(ws, key)),
        )? != 0)
    }

    pub fn remove(&mut self, ws: &str, key: &LinkKey) -> Result<bool> {
        Ok(self.0.exec(
            Query::delete()
                .from_table("links")
                .and_where(key_filter(ws, key)),
        )? != 0)
    }

    pub fn insert_preserved(&mut self, ws: &str, key: &LinkKey, row: &Link) -> Result<bool> {
        self.insert(
            ws,
            &key.subject,
            &key.predicate,
            &key.object,
            &row.props,
            &row.source,
            row.confidence,
            row.created,
        )
    }

    pub fn retarget(&mut self, ws: &str, from: &ObjRef, into: &ObjRef) -> Result<Vec<MovedLink>> {
        let mut rows = self.from(ws, from, None)?;
        rows.extend(self.to(ws, from, None)?);
        let mut moved = Vec::new();
        for row in rows {
            let before = LinkKey {
                subject: ObjRef::new(&row.subject_type, &row.subject_id),
                predicate: row.predicate.clone(),
                object: ObjRef::new(&row.object_type, &row.object_id),
            };
            if !self.remove(ws, &before)? {
                continue;
            }
            let swap = |target: &ObjRef| {
                if target == from {
                    into.clone()
                } else {
                    target.clone()
                }
            };
            let after = LinkKey {
                subject: swap(&before.subject),
                predicate: before.predicate.clone(),
                object: swap(&before.object),
            };
            if self.insert_preserved(ws, &after, &row)? {
                moved.push(MovedLink { before, after });
            }
        }
        Ok(moved)
    }

    pub fn restore(&mut self, ws: &str, moved: &[MovedLink]) -> Result<()> {
        for m in moved {
            let Some(row) = self.get(ws, &m.after)? else {
                continue;
            };
            self.remove(ws, &m.after)?;
            self.insert_preserved(ws, &m.before, &row)?;
        }
        Ok(())
    }
}
