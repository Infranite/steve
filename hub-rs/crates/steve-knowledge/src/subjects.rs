//! Subjects: what Steve knows about one person, organization, project or bot, and where it learned
//! it. A subject is an `about` object of a memory or document; a project also gathers memories its
//! items left and pending `AGENTS.md` proposals. `GET /kb/subjects` lists them with their category
//! (`person` | `org` | `project` | `bot` | `other`), and `GET /kb/subjects/{type}/{id}` gives one
//! subject's memories, documents, project proposals and recent uses.

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use steve_modules::{ApiError, ApiResult, Caller, Modules};
use steve_store::base::mems::{Mem, MemFilter};
use steve_store::base::{ObjRef, Viewer};
use steve_store::knowledge::{
    DocFilter, DocRow, Documents, Memories, MemoryEntries, MemoryEntryRow, MemoryKind,
    ProjectProposals, SourceRow,
};
use steve_store::{Contacts, ItemEvidence, Read, References, StoreError};

use crate::memory_file;
use crate::proposals::proposal_out;
use crate::provenance::{self, add_used, use_counts};
use crate::service::{doc_brief, mem_json_for, memory_entry_json, memory_subject_name, prepare};

/// How many recent uses a subject shows.
const USES_SHOWN: usize = 12;

pub fn routes() -> Router<Modules> {
    Router::new()
        .route("/kb/subjects", get(list_route))
        .route("/kb/subjects/{kind}/{id}", get(get_route))
}

async fn list_route(State(m): State<Modules>, who: Caller) -> ApiResult<Json<Value>> {
    m.blocking(move |m| list(m, &who).map(Json)).await
}

async fn get_route(
    State(m): State<Modules>,
    who: Caller,
    Path((kind, id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    m.blocking(move |m| one(m, &who, &ObjRef::new(&kind, &id)).map(Json))
        .await
}

/// Where a subject's own page is.
pub fn subject_href(r: &ObjRef) -> String {
    if memory_file::is_unresolved_subject(&r.id) {
        return String::new();
    }
    match r.kind.as_str() {
        "party" => format!("#/contacts/{}", r.id),
        "item" => format!("#/items/{}", r.id),
        "bot" => format!("#/bots/{}", r.id),
        "project" => format!("#/projects/{}", r.id),
        "space" => format!("#/channels/space/{}", r.id),
        "persona" => format!("#/channels/personas/{}", r.id),
        "me" => "#/contacts/me".into(),
        _ => String::new(),
    }
}

/// Classifies a subject into the knowledge page sections: `person`, `org`, `project`, `bot`, `other`.
fn subject_category(
    c: &mut impl Read,
    ws: &str,
    r: &ObjRef,
) -> Result<(&'static str, Option<String>), StoreError> {
    match r.kind.as_str() {
        "project" => Ok(("project", None)),
        "org" => Ok(("org", Some("org".into()))),
        "party" => {
            if memory_file::is_unresolved_subject(&r.id) {
                return Ok(("person", Some("contact".into())));
            }
            let pk = References(c).party_kind(ws, &r.id)?;
            let cat = match pk.as_deref() {
                Some("org" | "team") => "org",
                _ => "person",
            };
            Ok((cat, pk))
        }
        "me" => Ok(("person", Some("contact".into()))),
        "bot" => Ok(("bot", None)),
        _ => Ok(("other", None)),
    }
}

pub(crate) fn canonical_party_id(
    c: &mut impl Read,
    ws: &str,
    id: &str,
) -> Result<String, StoreError> {
    if memory_file::is_unresolved_subject(id) {
        return Ok(id.to_string());
    }
    let mut contacts = Contacts::new(c);
    let Some(start) = contacts.party(id)? else {
        return Ok(id.to_string());
    };
    if start.workspace_id != ws {
        return Ok(id.to_string());
    }
    if start.status == "merged" && start.merged_into.is_some() {
        let resolved = contacts
            .current_party(&start.id)?
            .filter(|p| p.workspace_id == ws)
            .map(|p| p.id)
            .unwrap_or(start.id);
        if resolved != id {
            tracing::debug!(ws, from = id, into = %resolved, "resolved merged party subject");
        }
        return Ok(resolved);
    }
    Ok(start.id)
}

struct Canonicalizer<'a> {
    ws: &'a str,
    user: &'a str,
    me_party: Option<&'a str>,
    party_cache: HashMap<String, ObjRef>,
}

impl<'a> Canonicalizer<'a> {
    fn new(viewer: &'a Viewer, me_party: Option<&'a str>) -> Self {
        Self {
            ws: &viewer.ws,
            user: &viewer.user,
            me_party,
            party_cache: HashMap::new(),
        }
    }

    fn canonical(&mut self, c: &mut impl Read, r: &ObjRef) -> Result<ObjRef, StoreError> {
        match r.kind.as_str() {
            "party" => {
                if let Some(cached) = self.party_cache.get(&r.id) {
                    return Ok(cached.clone());
                }
                let resolved_id = canonical_party_id(c, self.ws, &r.id)?;
                let target = if self.me_party == Some(resolved_id.as_str()) {
                    ObjRef::new("me", "me")
                } else {
                    ObjRef::new("party", &resolved_id)
                };
                self.party_cache.insert(r.id.clone(), target.clone());
                Ok(target)
            }
            "me" if r.id == "me" || (!self.user.is_empty() && r.id == self.user) => {
                Ok(ObjRef::new("me", "me"))
            }
            _ => Ok(r.clone()),
        }
    }
}

fn canonical_unique(
    canon: &mut Canonicalizer<'_>,
    c: &mut impl Read,
    refs: impl IntoIterator<Item = ObjRef>,
) -> Result<Vec<ObjRef>, StoreError> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for r in refs {
        let resolved = canon.canonical(c, &r)?;
        if seen.insert(resolved.clone()) {
            out.push(resolved);
        }
    }
    Ok(out)
}

/// Everything visible to the viewer, gathered once: legacy memories, file-backed `memory_entries`,
/// documents with their sources, and which project each item belongs to.
struct Seen {
    mems: Vec<Mem>,
    entries: Vec<MemoryEntryRow>,
    docs: Vec<(DocRow, SourceRow)>,
    project_of: HashMap<String, String>,
    me_party: Option<String>,
}

fn seen(c: &mut impl Read, viewer: &Viewer) -> Result<Seen, StoreError> {
    let mems = Memories(c).all(
        viewer,
        &MemFilter {
            include_never: true,
            ..MemFilter::default()
        },
    )?;
    let entries: Vec<MemoryEntryRow> = MemoryEntries(c)
        .list_non_deleted_ws(&viewer.ws)?
        .into_iter()
        .filter(|e| e.kind != MemoryKind::Overview && viewer.sees(&e.visibility, &e.created_by))
        .collect();
    let rows = Documents(c).docs_visible(
        viewer,
        &DocFilter {
            limit: 5000,
            ..DocFilter::default()
        },
    )?;
    let mut sources: Vec<SourceRow> = Vec::new();
    let mut docs = Vec::with_capacity(rows.len());
    for d in rows {
        if !sources.iter().any(|s| s.id == d.source_id)
            && let Some(s) = Documents(c).source(&d.source_id)?
        {
            sources.push(s);
        }
        if let Some(s) = sources.iter().find(|s| s.id == d.source_id) {
            docs.push((d, s.clone()));
        }
    }
    let project_of = ItemEvidence(c).projects(&viewer.ws)?.into_iter().collect();
    let me_party = if !viewer.user.is_empty() {
        match Contacts::new(c).user_party(&viewer.ws, &viewer.user)? {
            Some(id) => Some(canonical_party_id(c, &viewer.ws, &id)?),
            None => None,
        }
    } else {
        None
    };
    Ok(Seen {
        mems,
        entries,
        docs,
        project_of,
        me_party,
    })
}

/// The subjects a memory is about: its `about` objects, and the project of the item it came from.
fn mem_subjects(m: &Mem, s: &Seen) -> Vec<ObjRef> {
    let mut out = m.about.clone();
    if m.source_type == "item"
        && let Some(p) = m.source_id.as_deref().and_then(|i| s.project_of.get(i))
    {
        let r = ObjRef::new("project", p);
        if !out.contains(&r) {
            out.push(r);
        }
    }
    out
}

/// The subjects a document is about: its `about` rows.
fn doc_subjects(c: &mut impl Read, d: &DocRow) -> Result<Vec<ObjRef>, StoreError> {
    Documents(c).doc_about(&d.id)
}

#[derive(Default)]
struct Tally {
    mems: i64,
    candidates: i64,
    docs: i64,
    proposals: i64,
    last: i64,
}

/// `GET /kb/subjects`: `[{type, id, name, category, party_kind, href, mems, candidates, docs,
/// proposals, last}]`, most known first.
pub fn list(m: &Modules, who: &Caller) -> ApiResult<Value> {
    prepare(m, who)?;
    let viewer = m.viewer(who)?;
    crate::read_api(&m.store, |c| {
        let s = seen(c, &viewer)?;
        let mut canon = Canonicalizer::new(&viewer, s.me_party.as_deref());
        let mut order: Vec<ObjRef> = Vec::new();
        let mut tally: HashMap<ObjRef, Tally> = HashMap::new();
        let mut bump = |r: ObjRef, f: &dyn Fn(&mut Tally)| {
            if !tally.contains_key(&r) {
                order.push(r.clone());
            }
            f(tally.entry(r).or_default());
        };
        for x in &s.mems {
            for r in canonical_unique(&mut canon, c, mem_subjects(x, &s))? {
                let (cand, at) = (x.status == "candidate", x.updated);
                bump(r, &|t| {
                    t.mems += 1;
                    t.candidates += cand as i64;
                    t.last = t.last.max(at);
                });
            }
        }
        let mut entry_doc_ids: HashMap<ObjRef, String> = HashMap::new();
        for e in &s.entries {
            let r = canon.canonical(c, &ObjRef::new(&e.subject_type, &e.subject_id))?;
            if let Some(ref did) = e.doc_id {
                entry_doc_ids
                    .entry(r.clone())
                    .or_insert_with(|| did.clone());
            }
            let at = e.updated_at;
            bump(r, &|t| {
                t.mems += 1;
                t.last = t.last.max(at);
            });
        }
        for (d, _) in &s.docs {
            let doc_refs = doc_subjects(c, d)?;
            for r in canonical_unique(&mut canon, c, doc_refs)? {
                let at = d.updated;
                bump(r, &|t| {
                    t.docs += 1;
                    t.last = t.last.max(at);
                });
            }
        }
        for p in ProjectProposals(c).list(&viewer.ws, None, Some("pending"))? {
            if let Some(pid) = p.project_id.as_deref() {
                let r = canon.canonical(c, &ObjRef::new("project", pid))?;
                let at = p.updated;
                bump(r, &|t| {
                    t.proposals += 1;
                    t.last = t.last.max(at);
                });
            }
        }
        let mut out = Vec::new();
        for r in order {
            let t = &tally[&r];
            let (category, party_kind) = subject_category(c, &viewer.ws, &r)?;
            let name = match References(c).in_workspace(&viewer, &r)? {
                Some(n) if !n.trim().is_empty() => n,
                _ => memory_subject_name(
                    c,
                    &viewer,
                    &r.kind,
                    &r.id,
                    entry_doc_ids.get(&r).map(String::as_str),
                ),
            };
            out.push(json!({
                "type": r.kind,
                "id": r.id,
                "name": name,
                "category": category,
                "party_kind": party_kind,
                "href": subject_href(&r),
                "mems": t.mems,
                "candidates": t.candidates,
                "docs": t.docs,
                "proposals": t.proposals,
                "last": t.last,
            }));
        }
        out.sort_by(|a, b| {
            let n = |v: &Value| {
                v["mems"].as_i64().unwrap_or(0)
                    + v["docs"].as_i64().unwrap_or(0)
                    + v["proposals"].as_i64().unwrap_or(0)
            };
            n(b).cmp(&n(a))
                .then_with(|| b["last"].as_i64().cmp(&a["last"].as_i64()))
        });
        Ok(Value::Array(out))
    })
}

fn entry_matches_subject(
    canon: &mut Canonicalizer<'_>,
    c: &mut impl Read,
    e: &MemoryEntryRow,
    target: &ObjRef,
) -> Result<bool, StoreError> {
    Ok(&canon.canonical(c, &ObjRef::new(&e.subject_type, &e.subject_id))? == target)
}

/// `GET /kb/subjects/{type}/{id}`: `{type, id, name, category, party_kind, href, mems: [Mem…],
/// docs: [DocBrief…], proposals: [ProposalOut…], uses: […]}`.
pub fn one(m: &Modules, who: &Caller, r: &ObjRef) -> ApiResult<Value> {
    prepare(m, who)?;
    let viewer = m.viewer(who)?;
    crate::read_api(&m.store, |c| {
        let s = seen(c, &viewer)?;
        let mut canon = Canonicalizer::new(&viewer, s.me_party.as_deref());
        let target = canon.canonical(c, r)?;
        let mut matching_entries = Vec::new();
        for e in &s.entries {
            if entry_matches_subject(&mut canon, c, e, &target)? {
                matching_entries.push(e);
            }
        }
        let ref_name = References(c).in_workspace(&viewer, &target)?;
        if ref_name.is_none() && target.kind != "me" && matching_entries.is_empty() {
            return Err(ApiError::not_found("对象"));
        }
        let name = ref_name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| {
                let doc_id = matching_entries.iter().find_map(|e| e.doc_id.as_deref());
                memory_subject_name(c, &viewer, &target.kind, &target.id, doc_id)
            });
        let (category, party_kind) = subject_category(c, &viewer.ws, &target)?;
        let mem_uses = use_counts(c, &who.ws, "mem")?;
        let doc_uses = use_counts(c, &who.ws, "chunk")?;
        let mut objs = Vec::new();
        let mut mems_with_ts: Vec<(i64, String, Value)> = Vec::new();
        for x in &s.mems {
            if canonical_unique(&mut canon, c, mem_subjects(x, &s))?.contains(&target) {
                let mut v = mem_json_for(c, &viewer, x);
                add_used(&mut v, &mem_uses);
                objs.push(("mem".to_string(), x.id.clone()));
                mems_with_ts.push((x.updated, x.id.clone(), v));
            }
        }
        for e in matching_entries {
            if let Some((_, v)) = memory_entry_json(c, &viewer, e) {
                objs.push(("memory_entry".to_string(), e.id.clone()));
                mems_with_ts.push((e.updated_at, e.id.clone(), v));
            }
        }
        mems_with_ts.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let mems_out: Vec<Value> = mems_with_ts.into_iter().map(|(_, _, v)| v).collect();
        let mut docs_out = Vec::new();
        for (d, src) in &s.docs {
            let doc_refs = doc_subjects(c, d)?;
            if canonical_unique(&mut canon, c, doc_refs)?.contains(&target) {
                let mut v = doc_brief(d, src);
                add_used(&mut v, &doc_uses);
                objs.push(("chunk".to_string(), d.id.clone()));
                docs_out.push(v);
            }
        }
        let proposals_out =
            if target.kind == "project" && !memory_file::is_unresolved_subject(&target.id) {
                ProjectProposals(c)
                    .list(&viewer.ws, Some(&target.id), None)?
                    .iter()
                    .map(|p| proposal_out(c, p))
                    .collect::<ApiResult<Vec<_>>>()?
            } else {
                Vec::new()
            };
        let uses = provenance::recent_uses(c, &who.ws, &objs, USES_SHOWN)?;
        Ok(json!({
            "type": target.kind,
            "id": target.id,
            "name": name,
            "category": category,
            "party_kind": party_kind,
            "href": subject_href(&target),
            "mems": mems_out,
            "docs": docs_out,
            "proposals": proposals_out,
            "uses": uses,
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hrefs_by_type() {
        assert_eq!(
            subject_href(&ObjRef::new("party", "ct_1")),
            "#/contacts/ct_1"
        );
        assert_eq!(
            subject_href(&ObjRef::new("project", "prj_1")),
            "#/projects/prj_1"
        );
        assert_eq!(subject_href(&ObjRef::new("x", "1")), "");
    }

    #[test]
    fn a_project_gathers_what_its_items_left() {
        let s = Seen {
            mems: Vec::new(),
            entries: Vec::new(),
            docs: Vec::new(),
            project_of: HashMap::from([("ST-1".to_string(), "prj_1".to_string())]),
            me_party: None,
        };
        let mut m = test_mem();
        m.source_type = "item".into();
        m.source_id = Some("ST-1".into());
        m.about = vec![ObjRef::new("party", "ct_1")];
        assert_eq!(
            mem_subjects(&m, &s),
            vec![
                ObjRef::new("party", "ct_1"),
                ObjRef::new("project", "prj_1")
            ]
        );
        m.source_id = Some("ST-2".into());
        assert_eq!(mem_subjects(&m, &s), vec![ObjRef::new("party", "ct_1")]);
    }

    fn test_mem() -> Mem {
        Mem {
            id: "mm_1".into(),
            workspace_id: "w".into(),
            kind: "fact".into(),
            text: "t".into(),
            source_type: "me".into(),
            source_id: None,
            source_label: String::new(),
            visibility: steve_store::base::Visibility::Private,
            level: steve_store::base::Level::Conclusion,
            status: "confirmed".into(),
            valid_until: None,
            writer: "me".into(),
            decision_id: None,
            created_by: "u".into(),
            created: 0,
            updated: 0,
            pinned: false,
            about: Vec::new(),
        }
    }
}
