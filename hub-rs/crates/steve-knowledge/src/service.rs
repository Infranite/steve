//! The knowledge REST operations of slice K1: search, sources (read only),
//! documents, notes and memories. Ownership first, then the store; handlers stay thin.

use std::time::Instant;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use steve_modules::{ApiError, ApiResult, Caller, Check, Modules};
use steve_store::base::mems::{Mem, MemFilter, NewMem};
use steve_store::base::{Level, ObjRef, Viewer, Visibility};
use steve_store::knowledge::{
    Chunks, Documents, EntryStatus, Memories, MemoryEntries, MemoryEntryRow, MemoryEvidences,
    MemoryKind, MemoryRevisions, Observations, RejectedPatterns, RevisionStatus,
};
use steve_store::{Contacts, Read, References, StoreError};

use crate::index;
use crate::memory_file;
use crate::notes::{self, NewNote};
use crate::retrieve::{self, Purpose, Query};
use crate::sources;
use crate::state::Knowledge;
use crate::sync;
use steve_store::knowledge::{DocFilter, DocRow, SourceRow};

/// What a document and a note are called in messages.
pub const NOUN_DOC: &str = "文档";
pub const NOUN_NOTE: &str = "笔记";

const MEM_KINDS: [&str; 6] = ["fact", "decision", "preference", "rule", "summary", "event"];

/// `null` and absent are different (`null` = back to following the source).
fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Ok(Some(Option::deserialize(d)?))
}

/// Creates the built-in sources on a workspace's first knowledge request.
pub fn prepare(m: &Modules, who: &Caller) -> ApiResult<()> {
    if m.store.read(|c| sources::has_builtin(c, &who.ws))? {
        return Ok(());
    }
    let now = m.clock.now();
    m.store
        .write(|w| sources::ensure_builtin(w, &who.ws, &who.me, now))?;
    Ok(())
}

fn ref_noun(kind: &str) -> &'static str {
    match kind {
        "party" => "联系人",
        "item" => "事项",
        "bot" => "Bot",
        "project" => "项目",
        "space" => "空间",
        "persona" => "对外身份",
        _ => "对象",
    }
}

/// Every `about` object must exist in the workspace (`404 没有这个<名词>`).
fn check_about(c: &mut impl Read, viewer: &Viewer, about: &[ObjRef]) -> ApiResult<()> {
    for a in about {
        if !References(c).exists(viewer, a)? {
            return Err(ApiError::not_found(ref_noun(&a.kind)));
        }
    }
    Ok(())
}

// ---- search

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SearchScope {
    #[default]
    Knowledge,
    Records,
    All,
}

impl SearchScope {
    fn parse(raw: Option<&str>) -> ApiResult<Self> {
        match raw.map(str::trim) {
            None | Some("") | Some("knowledge") => Ok(Self::Knowledge),
            Some("records") => Ok(Self::Records),
            Some("all") => Ok(Self::All),
            Some(_) => Err(ApiError::invalid("scope")),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct SearchParams {
    pub q: Option<String>,
    pub kind: Option<String>,
    pub scope: Option<String>,
    pub limit: Option<String>,
}

/// `GET /kb/search` (`Purpose::Search`, viewer = me); records the use when knowledge is searched.
/// `scope` defaults to `knowledge` (never mixing work-item/chat records into knowledge recall);
/// `records` searches work items and main-thread chat; `all` returns both as distinct lists.
pub fn search(m: &Modules, kb: &Knowledge, who: &Caller, p: SearchParams) -> ApiResult<Value> {
    let started = Instant::now();
    let q = p.q.unwrap_or_default();
    let scope = SearchScope::parse(p.scope.as_deref())?;
    let limit = match p.limit.as_deref() {
        None | Some("") => 10,
        Some(s) => s
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=20).contains(n))
            .ok_or_else(|| ApiError::invalid("limit"))?,
    };
    Check::new().len("q", q.trim(), 1, 200).done()?;
    prepare(m, who)?;
    let kinds: Option<Vec<String>> = p
        .kind
        .filter(|k| !k.is_empty())
        .map(|k| k.split(',').map(|s| s.trim().to_string()).collect());
    let viewer = m.viewer(who)?;
    let now = m.clock.now();
    let (hits, semantic_down, records) = m.store.read(|c| {
        let (hits, semantic_down) = if matches!(scope, SearchScope::Knowledge | SearchScope::All) {
            let kinds_ref: Option<Vec<&str>> = kinds
                .as_ref()
                .map(|v| v.iter().map(String::as_str).collect());
            let mut query = Query::new(kb.store(), &viewer, &q, Purpose::Search);
            query.k = limit;
            query.now = now;
            query.kinds = kinds_ref.as_deref();
            let found = retrieve::retrieve_all(c, &query)?;
            (found.hits, found.semantic_down)
        } else {
            (Vec::new(), false)
        };
        let records = if matches!(scope, SearchScope::Records | SearchScope::All) {
            retrieve::search_records(c, &viewer, &q, limit)?
        } else {
            Vec::new()
        };
        Ok::<_, StoreError>((hits, semantic_down, records))
    })?;
    if matches!(scope, SearchScope::Knowledge | SearchScope::All) {
        m.store
            .write(|tx| retrieve::record_use(tx, &who.ws, ("search", &who.me), &q, &hits))?;
    }
    let hits: Vec<_> = hits
        .into_iter()
        .map(|mut h| {
            h.label = crate::index::doc_label_shown(&h.label);
            h
        })
        .collect();
    Ok(json!({
        "hits": hits,
        "records": records,
        "took_ms": started.elapsed().as_millis() as u64,
        "semantic_down": semantic_down,
    }))
}

// ---- sources

/// `GET /kb/sources`.
pub fn list_sources(m: &Modules, who: &Caller) -> ApiResult<Value> {
    prepare(m, who)?;
    Ok(m.store.read(|c| {
        let list = Documents(c)
            .sources(&who.ws)?
            .iter()
            .map(|s| sources::source_json(c, s))
            .collect::<Result<Vec<_>, StoreError>>()?;
        Ok::<_, StoreError>(Value::Array(list))
    })?)
}

// ---- documents

/// `own_doc(ws, me, id)`: exists, not deleted, in the caller's workspace, visible to them.
pub fn own_doc(
    c: &mut impl Read,
    viewer: &Viewer,
    id: &str,
    noun: &str,
) -> ApiResult<(DocRow, SourceRow)> {
    let found = match Documents(c).doc(id)? {
        Some(d) if d.workspace_id == viewer.ws && d.status != "deleted" => {
            Documents(c).source(&d.source_id)?.map(|s| (d, s))
        }
        _ => None,
    };
    match found {
        Some((d, s)) if viewer.sees(&d.eff_visibility(&s), &d.created_by) => Ok((d, s)),
        _ => Err(ApiError::not_found(noun)),
    }
}

/// `DocBrief`.
pub fn doc_brief(d: &DocRow, s: &SourceRow) -> Value {
    json!({
        "id": d.id,
        "source": {"id": s.id, "kind": s.kind, "name": crate::sources::name_shown(&s.kind, &s.name)},
        "title": d.title.clone(),
        "ref": d.r#ref,
        "visibility": d.eff_visibility(s),
        "level": d.eff_level(s),
        "inherited": {"visibility": d.visibility.is_none(), "level": d.level.is_none()},
        "status": d.status,
        "chunks": d.chunks,
        "updated": d.updated,
    })
}

/// `Doc`: the brief plus body (notes only), about, tags, preview, uses, error.
pub fn doc_json(c: &mut impl Read, viewer: &Viewer, d: &DocRow, s: &SourceRow) -> ApiResult<Value> {
    let mut v = doc_json_bare(c, viewer, d, s)?;
    add_uses(c, &mut v, &d.workspace_id, &d.id)?;
    Ok(v)
}

/// `doc_json` without `uses`. Counting uses scans the retrieval log, so the write paths build
/// this inside the transaction and add the count after commit, on a reader.
fn doc_json_bare(
    c: &mut impl Read,
    viewer: &Viewer,
    d: &DocRow,
    s: &SourceRow,
) -> ApiResult<Value> {
    let mut v = doc_brief(d, s);
    let about = Documents(c)
        .doc_about(&d.id)?
        .into_iter()
        .map(|a| {
            let name = References(c).in_workspace(viewer, &a)?.unwrap_or_default();
            Ok(json!({"type": a.kind, "id": a.id, "name": name}))
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    let preview: Vec<Value> = Documents(c)
        .doc_chunks(&d.id, 50)?
        .into_iter()
        .map(|(seq, heading, text)| json!({"seq": seq, "heading": heading, "text": text}))
        .collect();
    let o = v
        .as_object_mut()
        .ok_or_else(|| ApiError::Internal("doc shape".into()))?;
    if s.kind == "notes" {
        o.insert("body".into(), json!(d.body.clone().unwrap_or_default()));
    }
    o.insert("about".into(), json!(about));
    o.insert("tags".into(), json!(d.tags));
    o.insert("preview".into(), json!(preview));
    o.insert("error".into(), json!(d.error));
    Ok(v)
}

fn add_uses(c: &mut impl Read, v: &mut Value, ws: &str, id: &str) -> ApiResult<()> {
    let n = Documents(c).uses_of(ws, id)?;
    if let Some(o) = v.as_object_mut() {
        o.insert("uses".into(), json!(n));
    }
    Ok(())
}

/// After a write: the doc built in the transaction, with its use count read outside it.
fn with_uses(m: &Modules, ws: &str, mut v: Value) -> ApiResult<Value> {
    let id = v
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    crate::read_api(&m.store, |c| add_uses(c, &mut v, ws, &id))?;
    Ok(v)
}

#[derive(Debug, Default, Deserialize)]
pub struct DocsParams {
    pub source: Option<String>,
    pub q: Option<String>,
    pub before: Option<String>,
    pub limit: Option<String>,
}

/// `GET /kb/docs`.
pub fn list_docs(m: &Modules, who: &Caller, p: DocsParams) -> ApiResult<Value> {
    let limit = match p.limit.as_deref() {
        None | Some("") => 50,
        Some(s) => s
            .parse::<i64>()
            .ok()
            .filter(|n| (1..=200).contains(n))
            .ok_or_else(|| ApiError::invalid("limit"))?,
    };
    let before = match p.before.as_deref() {
        None | Some("") => None,
        Some(s) => Some(s.parse::<i64>().map_err(|_| ApiError::invalid("before"))?),
    };
    prepare(m, who)?;
    let viewer = m.viewer(who)?;
    Ok(m.store.read(|c| {
        let f = DocFilter {
            source: p.source.filter(|s| !s.is_empty()),
            q: p.q,
            before,
            limit,
        };
        let docs = Documents(c).docs_visible(&viewer, &f)?;
        let mut out = Vec::with_capacity(docs.len());
        let mut cache: Vec<SourceRow> = Vec::new();
        for d in &docs {
            if !cache.iter().any(|s| s.id == d.source_id)
                && let Some(s) = Documents(c).source(&d.source_id)?
            {
                cache.push(s);
            }
            if let Some(s) = cache.iter().find(|s| s.id == d.source_id) {
                out.push(doc_brief(d, s));
            }
        }
        Ok::<_, StoreError>(Value::Array(out))
    })?)
}

/// `GET /kb/docs/:id`.
pub fn get_doc(m: &Modules, who: &Caller, id: &str) -> ApiResult<Value> {
    let viewer = m.viewer(who)?;
    crate::read_api(&m.store, |c| {
        let (d, s) = own_doc(c, &viewer, id, NOUN_DOC)?;
        doc_json(c, &viewer, &d, &s)
    })
}

#[derive(Debug, Default, Deserialize)]
pub struct DocPatch {
    #[serde(default, deserialize_with = "nullable")]
    pub visibility: Option<Option<Visibility>>,
    #[serde(default, deserialize_with = "nullable")]
    pub level: Option<Option<Level>>,
    #[serde(default)]
    pub about: Option<Vec<ObjRef>>,
}

/// `PATCH /kb/docs/:id`: own scope (`null` = follow the source again) and `about`.
pub fn patch_doc(m: &Modules, who: &Caller, id: &str, b: DocPatch) -> ApiResult<Value> {
    Check::new()
        .that("about", b.about.as_ref().is_none_or(|a| a.len() <= 20))
        .done()?;
    let viewer = m.viewer(who)?;
    let now = m.clock.now();
    let out = m.store.write(|tx| {
        let (d, s) = own_doc(tx, &viewer, id, NOUN_DOC)?;
        if let Some(about) = &b.about {
            check_about(tx, &viewer, about)?;
            Documents(tx).set_doc_about(&who.ws, &d.id, about)?;
        }
        let vis = b.visibility.clone().unwrap_or(d.visibility.clone());
        let level = b.level.unwrap_or(d.level);
        if vis != d.visibility || level != d.level {
            Documents(tx).set_doc_scope(&d.id, vis.as_ref(), level, now)?;
            let eff_vis = vis.clone().unwrap_or_else(|| s.visibility.clone());
            index::rescope(tx, "chunk", &d.id, &eff_vis, level.unwrap_or(s.level))?;
        }
        tx.audit(
            &who.ws,
            &who.me,
            "kb_doc.patch",
            &d.id,
            &json!({"visibility": vis, "level": level, "about": b.about.as_ref().map(Vec::len)}),
        )?;
        let (d, s) = own_doc_any(tx, &d.id)?;
        crate::state::emit_change(tx, &who.ws, &d.id);
        doc_json_bare(tx, &viewer, &d, &s)
    })?;
    with_uses(m, &who.ws, out)
}

/// The row again after a write, without the visibility check (the caller may have narrowed it).
fn own_doc_any(c: &mut impl Read, id: &str) -> ApiResult<(DocRow, SourceRow)> {
    let d = Documents(c)
        .doc(id)?
        .ok_or_else(|| ApiError::not_found(NOUN_DOC))?;
    let s = Documents(c)
        .source(&d.source_id)?
        .ok_or_else(|| ApiError::not_found(NOUN_DOC))?;
    Ok((d, s))
}

/// `DELETE /kb/docs/:id`: notes are deleted, files leave the knowledge base; folder documents
/// follow their origin and cannot be deleted here.
pub fn delete_doc(m: &Modules, who: &Caller, id: &str) -> ApiResult<Value> {
    let viewer = m.viewer(who)?;
    m.store.write(|tx| {
        let (d, s) = own_doc(tx, &viewer, id, NOUN_DOC)?;
        match s.kind.as_str() {
            "notes" | "files" => {}
            "folder" => {
                return Err(ApiError::rule(steve_i18n::t!(
                    "knowledge.doc.delete_folder"
                )));
            }
            _ => return Err(ApiError::rule(steve_i18n::t!("knowledge.doc.delete_other"))),
        }
        index::delete_doc(tx, &d.id)?;
        let action = if s.kind == "notes" {
            "kb_note.delete"
        } else {
            "kb_doc.remove"
        };
        tx.audit(&who.ws, &who.me, action, &d.id, &json!({}))?;
        crate::state::emit_change(tx, &who.ws, id);
        Ok::<_, ApiError>(())
    })?;
    Ok(json!({"ok": true}))
}

// ---- notes

#[derive(Debug, Deserialize)]
pub struct NoteBody {
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub visibility: Option<Visibility>,
    #[serde(default)]
    pub level: Option<Level>,
    #[serde(default)]
    pub about: Vec<ObjRef>,
}

/// `POST /kb/notes`.
pub fn create_note(m: &Modules, who: &Caller, b: NoteBody) -> ApiResult<Value> {
    Check::new()
        .len("title", b.title.trim(), 1, 120)
        .len("body", &b.body, 0, 200_000)
        .that("about", b.about.len() <= 20)
        .done()?;
    let viewer = m.viewer(who)?;
    let now = m.clock.now();
    let out = m.store.write(|tx| {
        check_about(tx, &viewer, &b.about)?;
        let id = notes::create(
            tx,
            &who.ws,
            &who.me,
            &NewNote {
                title: b.title.trim().to_string(),
                body: b.body.clone(),
                visibility: b.visibility.clone(),
                level: b.level,
                about: b.about.clone(),
            },
            now,
        )?;
        let (d, s) = own_doc_any(tx, &id)?;
        crate::state::emit_change(tx, &who.ws, &d.id);
        doc_json_bare(tx, &viewer, &d, &s)
    })?;
    with_uses(m, &who.ws, out)
}

#[derive(Debug, Default, Deserialize)]
pub struct NotePut {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
}

/// `PUT /kb/notes/:id`.
pub fn update_note(m: &Modules, who: &Caller, id: &str, b: NotePut) -> ApiResult<Value> {
    let title = b.title.as_deref().map(str::trim);
    Check::new()
        .opt_len("title", title, 1, 120)
        .opt_len("body", b.body.as_deref(), 0, 200_000)
        .done()?;
    let viewer = m.viewer(who)?;
    let now = m.clock.now();
    let out = m.store.write(|tx| {
        let (d, s) = own_doc(tx, &viewer, id, NOUN_NOTE)?;
        if s.kind != "notes" {
            return Err(ApiError::not_found(NOUN_NOTE));
        }
        notes::update(tx, &d, &who.me, title, b.body.as_deref(), now)?;
        let (d, s) = own_doc_any(tx, id)?;
        crate::state::emit_change(tx, &who.ws, &d.id);
        doc_json_bare(tx, &viewer, &d, &s)
    })?;
    with_uses(m, &who.ws, out)
}

// ---- memories

/// `Mem`, with `source_type`, the name of every `about` object (like `Doc.about`; an unknown object
/// has an empty name) and `origin`: where it came from, with a link ([`crate::provenance::origin`]). A fixed stored `source_label`
/// (“你写的”) comes in the request's language.
pub fn mem_json(c: &mut impl Read, m: &Mem) -> Value {
    mem_json_with(c, None, m)
}

/// Display historical/shared references with the reader's source visibility, not the writer's.
pub fn mem_json_for(c: &mut impl Read, viewer: &Viewer, m: &Mem) -> Value {
    mem_json_with(c, Some(viewer), m)
}

fn mem_json_with(c: &mut impl Read, viewer: Option<&Viewer>, m: &Mem) -> Value {
    let about: Vec<Value> = m
        .about
        .iter()
        .map(|a| {
            let name = match viewer {
                Some(v) => References(c).in_workspace(v, a),
                None => References(c).name_in_workspace(&m.workspace_id, a),
            }
            .ok()
            .flatten()
            .unwrap_or_default();
            json!({"type": a.kind, "id": a.id, "name": name})
        })
        .collect();
    let origin = crate::provenance::origin(c, m).unwrap_or(Value::Null);
    json!({
        "id": m.id, "kind": m.kind, "text": m.text, "source_type": m.source_type,
        "source_label": crate::sources::label_shown(&m.source_label), "level": m.level, "status": m.status,
        "visibility": m.visibility, "pinned": m.pinned, "about": about, "created": m.created, "updated": m.updated,
        "origin": origin,
    })
}

/// Resolves a readable display name for a `memory_entries` subject (contact/project lookup,
/// falling back to the memory doc title or stripped `unresolved:` slug).
pub(crate) fn memory_subject_name(
    c: &mut impl Read,
    viewer: &Viewer,
    subject_type: &str,
    subject_id: &str,
    doc_id: Option<&str>,
) -> String {
    if subject_type == "me" {
        return steve_i18n::t!("knowledge.mem.me");
    }
    let obj = ObjRef::new(subject_type, subject_id);
    if let Ok(Some(name)) = References(c).in_workspace(viewer, &obj)
        && !name.trim().is_empty()
    {
        return name;
    }
    if let Some(did) = doc_id
        && let Ok(Some(doc)) = Documents(c).doc(did)
        && !doc.title.trim().is_empty()
    {
        return doc.title;
    }
    subject_id
        .strip_prefix(memory_file::UNRESOLVED_PREFIX)
        .unwrap_or(subject_id)
        .to_string()
}

/// Renders one file-backed `memory_entries` row in the `Mem` API shape so `GET /kb/mems` and
/// `GET /kb/subjects/{type}/{id}` surface new file-as-truth memories alongside legacy `mems`.
pub(crate) fn memory_entry_json(
    c: &mut impl Read,
    viewer: &Viewer,
    e: &MemoryEntryRow,
) -> Option<(String, Value)> {
    if e.status == EntryStatus::Deleted || e.kind == MemoryKind::Overview {
        return None;
    }
    let text = match Chunks(c).disclosure(&e.workspace_id, "memory_entry", &e.id, 0) {
        Ok(Some((t, _, _))) if !t.trim().is_empty() => t,
        _ => match memory_file::read_entry_text_from_disk(c, e) {
            Ok(Some(t)) if !t.trim().is_empty() => t,
            _ => return None,
        },
    };
    let status = match e.status {
        EntryStatus::Active => "confirmed",
        EntryStatus::Stale => "stale",
        EntryStatus::Deleted => return None,
    };
    let about: Vec<Value> = if e.subject_type == "me" {
        Vec::new()
    } else {
        let name = memory_subject_name(
            c,
            viewer,
            &e.subject_type,
            &e.subject_id,
            e.doc_id.as_deref(),
        );
        vec![json!({ "type": e.subject_type, "id": e.subject_id, "name": name })]
    };
    let first_ev = MemoryEvidences(c)
        .list_for_entry(&e.id)
        .ok()
        .and_then(|mut v| {
            if v.is_empty() {
                None
            } else {
                Some(v.remove(0))
            }
        });
    let (origin_kind, source_type, origin_id, origin_label, origin_href) = match first_ev {
        Some(ev) => {
            let kind = match ev.origin_kind.as_str() {
                "chat" => "conversation",
                "item" => "item",
                "mail" => "mail",
                "tool" => "agent",
                "digest" | "space" => "space",
                "draft_diff" => "you",
                other => other,
            };
            let href = match ev.origin_kind.as_str() {
                "item" if !ev.origin_id.is_empty() => format!("#/items/{}", ev.origin_id),
                "mail" if !ev.origin_id.is_empty() => {
                    steve_types::routes::mail_thread_href(&ev.origin_id)
                }
                _ => String::new(),
            };
            let label = if ev.origin_label.trim().is_empty() {
                e.rel_path.clone()
            } else {
                ev.origin_label
            };
            (
                kind.to_string(),
                ev.origin_kind,
                (!ev.origin_id.is_empty()).then_some(ev.origin_id),
                label,
                href,
            )
        }
        None => (
            "you".to_string(),
            "file".to_string(),
            None,
            e.rel_path.clone(),
            String::new(),
        ),
    };
    let origin = json!({
        "kind": origin_kind,
        "type": source_type,
        "id": origin_id,
        "label": origin_label,
        "href": origin_href,
        "writer": e.origin_class.code(),
        "writer_name": Value::Null,
        "evidence": "",
    });
    let val = json!({
        "id": e.id,
        "kind": e.kind.code(),
        "text": text,
        "source_type": source_type,
        "source_label": origin_label,
        "level": e.level,
        "status": status,
        "visibility": e.visibility,
        "pinned": e.pinned,
        "about": about,
        "created": e.created_at,
        "updated": e.updated_at,
        "origin": origin,
        "used": { "count": e.use_count, "last": e.last_used_at },
        "rel_path": e.rel_path,
        "heading_path": e.heading_path,
        "confidence_tier": e.confidence_tier.code(),
        "origin_class": e.origin_class.code(),
        "source_tier": e.source_tier.as_i64(),
        "episode_count": e.episode_count,
    });
    Some((text, val))
}

#[derive(Debug, Default, Deserialize)]
pub struct MemsParams {
    pub status: Option<String>,
    pub kind: Option<String>,
    pub about_type: Option<String>,
    pub about_id: Option<String>,
    pub q: Option<String>,
}

/// `GET /kb/mems`: every memory the caller can see (including `never` ones: this is their
/// management view), combining file-backed `memory_entries` and legacy `mems`.
pub fn list_mems(m: &Modules, who: &Caller, p: MemsParams) -> ApiResult<Value> {
    let viewer = m.viewer(who)?;
    let f = MemFilter {
        statuses: p.status.iter().filter(|s| !s.is_empty()).cloned().collect(),
        include_never: true,
        limit: 0,
    };
    let q_lc =
        p.q.as_deref()
            .map(str::to_lowercase)
            .filter(|q| !q.is_empty());
    let status_filter = p.status.as_deref().filter(|s| !s.is_empty());
    let kind_filter = p.kind.as_deref().filter(|k| !k.is_empty());
    let about_filter = match (
        p.about_type.as_deref().filter(|s| !s.is_empty()),
        p.about_id.as_deref().filter(|s| !s.is_empty()),
    ) {
        (Some(t), Some(i)) => Some((t, i)),
        _ => None,
    };

    let rows = m.store.read(|c| {
        let mut combined: Vec<(i64, String, Value)> = Vec::new();
        let list = match about_filter {
            Some((t, i)) => Memories(c).about(&viewer, &ObjRef::new(t, i), &f)?,
            None => Memories(c).all(&viewer, &f)?,
        };
        let used = crate::provenance::use_counts(c, &who.ws, "mem")?;
        for x in &list {
            if kind_filter.is_some_and(|k| x.kind != k) {
                continue;
            }
            if q_lc
                .as_deref()
                .is_some_and(|q| !x.text.to_lowercase().contains(q))
            {
                continue;
            }
            let mut v = mem_json_for(c, &viewer, x);
            crate::provenance::add_used(&mut v, &used);
            combined.push((x.updated, x.id.clone(), v));
        }

        let me_party = if !viewer.user.is_empty() {
            Contacts::new(c).user_party(&viewer.ws, &viewer.user)?
        } else {
            None
        };
        for e in MemoryEntries(c).list_non_deleted_ws(&viewer.ws)? {
            if e.kind == MemoryKind::Overview || !viewer.sees(&e.visibility, &e.created_by) {
                continue;
            }
            let mapped_status = match e.status {
                EntryStatus::Active => "confirmed",
                EntryStatus::Stale => "stale",
                EntryStatus::Deleted => continue,
            };
            if status_filter.is_some_and(|s| s != mapped_status) {
                continue;
            }
            if kind_filter.is_some_and(|k| e.kind.code() != k) {
                continue;
            }
            if let Some((t, i)) = about_filter {
                let direct_match = e.subject_type == t && e.subject_id == i;
                let me_match = e.subject_type == "me"
                    && ((t == "me" && i == "me")
                        || (t == "party" && me_party.as_deref() == Some(i)));
                if !direct_match && !me_match {
                    continue;
                }
            }
            let Some((text, v)) = memory_entry_json(c, &viewer, &e) else {
                continue;
            };
            if q_lc
                .as_deref()
                .is_some_and(|q| !text.to_lowercase().contains(q))
            {
                continue;
            }
            combined.push((e.updated_at, e.id.clone(), v));
        }
        combined.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        Ok::<_, StoreError>(combined.into_iter().map(|(_, _, v)| v).collect::<Vec<_>>())
    })?;
    Ok(Value::Array(rows))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EntriesByKind {
    pub rule: usize,
    pub preference: usize,
    pub decision: usize,
    pub fact: usize,
    pub event: usize,
    pub overview: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ObservationsByKind {
    pub rule: usize,
    pub preference: usize,
    pub decision: usize,
    pub fact: usize,
    pub event: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ObservationsByTier {
    pub tier_1: usize,
    pub tier_2: usize,
    pub tier_3: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemoryDiagnostics {
    pub entries_total: usize,
    pub entries_by_kind: EntriesByKind,
    pub observations_pending: usize,
    pub observations_by_kind: ObservationsByKind,
    pub observations_by_tier: ObservationsByTier,
    pub revisions_proposed: usize,
    pub tombstones: usize,
}

fn viewer_sees_private_owned(
    c: &mut impl Read,
    viewer: &Viewer,
    visibility: &Visibility,
    owner: &str,
) -> steve_store::Result<bool> {
    if !viewer.sees(visibility, owner) {
        return Ok(false);
    }
    if *visibility == Visibility::Private
        && !owner.is_empty()
        && owner != viewer.user
        && steve_store::Members::new(c)
            .role(&viewer.ws, owner)?
            .is_some()
    {
        return Ok(false);
    }
    Ok(true)
}

/// `GET /kb/memory/diagnostics`: strongly-typed read-only observability snapshot of active
/// file-backed memories, pending observation buffer backlog, pending propose revisions, and
/// rejected tombstones visible to `who`.
pub fn memory_diagnostics(m: &Modules, who: &Caller) -> ApiResult<MemoryDiagnostics> {
    let viewer = m.viewer(who)?;
    m.store
        .read(|c| {
            let mut entries = Vec::new();
            for e in MemoryEntries(c).list_active_ws(&viewer.ws)? {
                if viewer_sees_private_owned(c, &viewer, &e.visibility, &e.created_by)? {
                    entries.push(e);
                }
            }
            let count_entry = |k: MemoryKind| entries.iter().filter(|e| e.kind == k).count();
            let entries_by_kind = EntriesByKind {
                rule: count_entry(MemoryKind::Rule),
                preference: count_entry(MemoryKind::Preference),
                decision: count_entry(MemoryKind::Decision),
                fact: count_entry(MemoryKind::Fact),
                event: count_entry(MemoryKind::Event),
                overview: count_entry(MemoryKind::Overview),
            };

            let mut pending_obs = Vec::new();
            for o in Observations(c).list_pending(&viewer.ws)? {
                if viewer_sees_private_owned(c, &viewer, &o.visibility, &o.created_by)? {
                    pending_obs.push(o);
                }
            }
            let count_obs = |k: MemoryKind| pending_obs.iter().filter(|o| o.kind == k).count();
            let observations_by_kind = ObservationsByKind {
                rule: count_obs(MemoryKind::Rule),
                preference: count_obs(MemoryKind::Preference),
                decision: count_obs(MemoryKind::Decision),
                fact: count_obs(MemoryKind::Fact),
                event: count_obs(MemoryKind::Event),
            };
            let count_tier = |t: i64| {
                pending_obs
                    .iter()
                    .filter(|o| o.source_tier.as_i64() == t)
                    .count()
            };
            let observations_by_tier = ObservationsByTier {
                tier_1: count_tier(1),
                tier_2: count_tier(2),
                tier_3: count_tier(3),
            };

            let mut revisions_proposed = 0usize;
            for rev in MemoryRevisions(c).list(&viewer.ws, Some(RevisionStatus::Proposed), 200)? {
                let (vis, owner) = if let Some(eid) = rev.entry_id.as_deref()
                    && let Some(e) = MemoryEntries(c).get(eid)?
                {
                    (e.visibility, e.created_by)
                } else if let Some(src) = Documents(c).source(&rev.source_id)? {
                    (src.visibility, src.created_by)
                } else {
                    (Visibility::Private, rev.actor.clone())
                };
                if viewer_sees_private_owned(c, &viewer, &vis, &owner)? {
                    revisions_proposed += 1;
                }
            }

            let mut tombstones = 0usize;
            for t in RejectedPatterns(c).list_ws(&viewer.ws)? {
                let (vis, owner) = if let Some(eid) = t.entry_id.as_deref()
                    && let Some(e) = MemoryEntries(c).get(eid)?
                {
                    (e.visibility, e.created_by)
                } else {
                    (Visibility::Private, t.created_by.clone())
                };
                if viewer_sees_private_owned(c, &viewer, &vis, &owner)? {
                    tombstones += 1;
                }
            }

            Ok::<_, StoreError>(MemoryDiagnostics {
                entries_total: entries.len(),
                entries_by_kind,
                observations_pending: pending_obs.len(),
                observations_by_kind,
                observations_by_tier,
                revisions_proposed,
                tombstones,
            })
        })
        .map_err(ApiError::from)
}

#[derive(Debug, Deserialize)]
pub struct MemBody {
    pub text: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub level: Option<Level>,
    #[serde(default)]
    pub visibility: Option<Visibility>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub about: Vec<ObjRef>,
}

/// `POST /kb/mems`: written by the user, so confirmed right away (`source_type=me`), and indexed
/// in the same transaction.
pub fn create_mem(m: &Modules, who: &Caller, b: MemBody) -> ApiResult<Value> {
    let kind = b.kind.clone().unwrap_or_else(|| "fact".into());
    Check::new()
        .len("text", b.text.trim(), 1, 2000)
        .one_of("kind", &kind, &MEM_KINDS)
        .that("about", b.about.len() <= 10)
        .done()?;
    prepare(m, who)?;
    let viewer = m.viewer(who)?;
    let now = m.clock.now();
    let mem = m.store.write(|tx| {
        check_about(tx, &viewer, &b.about)?;
        let mem = Memories(tx).create(
            &who.ws,
            &NewMem {
                kind,
                text: b.text.trim().to_string(),
                source_type: "me".into(),
                visibility: b.visibility.clone().unwrap_or(Visibility::Private),
                level: b.level.unwrap_or(Level::Conclusion),
                status: "confirmed".into(),
                writer: "me".into(),
                created_by: who.me.clone(),
                pinned: b.pinned,
                about: b.about.clone(),
                ..Default::default()
            },
        )?;
        sync::sync_mem(tx, &mem.id, now)?;
        tx.audit(
            &who.ws,
            &who.me,
            "mem.create",
            &mem.id,
            &json!({"kind": mem.kind}),
        )?;
        Ok::<_, ApiError>(mem)
    })?;
    Ok(m.store
        .read(|c| Ok::<_, StoreError>(mem_json_for(c, &viewer, &mem)))?)
}
