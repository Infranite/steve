//! Memories about contacts, organizations and teams (slice P3):
//! `GET/POST /parties/:id/memories`, `PATCH/DELETE /mems/:id`, and the candidate an agent leaves
//! with `steve_contacts_remember`.
//!
//! What you write is `confirmed` at once. What an agent writes is a `candidate` with a `confirm` decision
//! (`subject_type = "mem"`); answering it is the knowledge module's handler (K3), so
//! the candidate is written the way K3 writes its own: a `mem_candidates` row
//! (`origin = tool`) and at most 20 open memory decisions per workspace.

use serde::{Deserialize, Serialize};
use serde_json::json;
use steve_store::base::mems::{Mem, MemFilter, MemPatch, NewMem};
use steve_store::base::{Level, ObjRef, Viewer, Visibility};
use steve_store::knowledge::{
    CandidateRows, Chunks, EntryStatus, Memories, MemoryEntries, MemoryKind,
};
use steve_store::{Contacts, DecisionRows, R, Read, Teams, W, now};

use super::repo::{PARTY, Party};
use super::service::start;
use crate::{ApiError, ApiResult, Caller, Check, FileMemoryOps, Modules};

/// Kinds a memory about a party may have.
const KINDS: [&str; 5] = ["fact", "decision", "preference", "rule", "event"];

/// What a memory of `kind` is called on screen (ST-41): preferences and rules are 长期记忆, facts,
/// events and summaries are 知识条目.
pub fn record_name(kind: &str) -> &'static str {
    match kind {
        "preference" | "rule" => "长期记忆",
        _ => "知识条目",
    }
}

/// The `Mem` shape (also what the knowledge module's `Candidate.mem` embeds).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MemOut {
    pub id: String,
    pub kind: String,
    pub text: String,
    pub source_label: String,
    pub level: Level,
    pub status: String,
    pub visibility: Visibility,
    pub pinned: bool,
    pub about: Vec<ObjRef>,
    pub created: i64,
}

impl From<&Mem> for MemOut {
    fn from(m: &Mem) -> Self {
        Self {
            id: m.id.clone(),
            kind: m.kind.clone(),
            text: m.text.clone(),
            source_label: crate::shown::source_label(&m.source_label),
            level: m.level,
            status: m.status.clone(),
            visibility: m.visibility.clone(),
            pinned: m.pinned,
            about: m.about.clone(),
            created: m.created,
        }
    }
}

/// Any active contact, organization or team the viewer owns; `me` = “我”. `404 没有这个联系人`.
fn own_any(r: &mut impl Read, viewer: &Viewer, id: &str, me: &Party) -> ApiResult<Party> {
    let id = if id == "me" { me.id.as_str() } else { id };
    let party = Contacts::new(r)
        .party(id)?
        .filter(|p| p.status != "deleted" && matches!(p.kind.as_str(), "org" | "team" | "contact"));
    let noun = match party.as_ref().map(|p| p.kind.as_str()) {
        Some("org") => "组织",
        Some("team") => "团队",
        _ => "联系人",
    };
    crate::own(party, viewer, noun)
}

/// `GET /parties/:id/memories`: every memory about the party the viewer can see, any status, `never`
/// included (this is the owner's own page; prompts and MCP never get them), newest first.
pub fn list(m: &Modules, who: &Caller, id: &str) -> ApiResult<Vec<MemOut>> {
    let (viewer, me) = start(m, who)?;
    let ops = m.registry.get_file_memory_ops();
    m.store
        .read::<_, steve_store::StoreError>(|r| Ok(list_in(r, &viewer, id, &me, ops)))?
}

/// Reads file-backed `memory_entries` associated with `party_id` (plus `me` when `party_id` is
/// the viewer's own contact party) from the cached `kb_chunks` prose without crossing into
/// `steve-knowledge`. Used by prompt cards and MCP where `Level::Never` and `Stale` entries are
/// intentionally excluded. Returns `(MemOut, updated_at)` sorted newest first.
pub(crate) fn file_mems_for_party(
    r: &mut impl Read,
    viewer: &Viewer,
    party_id: &str,
    include_never: bool,
) -> ApiResult<Vec<(MemOut, i64)>> {
    let me_party = if !viewer.user.is_empty() {
        Contacts::new(r).user_party(&viewer.ws, &viewer.user)?
    } else {
        None
    };
    let mut entries = MemoryEntries(r).list_by_subject(&viewer.ws, PARTY, party_id)?;
    if me_party.as_deref() == Some(party_id) {
        entries.extend(MemoryEntries(r).list_by_subject(&viewer.ws, "me", "me")?);
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for e in entries {
        if e.status != EntryStatus::Active
            || e.kind == MemoryKind::Overview
            || !viewer.sees(&e.visibility, &e.created_by)
            || (!include_never && e.level == Level::Never)
            || !seen.insert(e.id.clone())
        {
            continue;
        }
        let Some((text, _, _)) = Chunks(r).disclosure(&viewer.ws, "memory_entry", &e.id, 0)? else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        let about = if e.subject_type == "me" {
            Vec::new()
        } else {
            vec![ObjRef::new(&e.subject_type, &e.subject_id)]
        };
        out.push((
            MemOut {
                id: e.id,
                kind: e.kind.code().to_string(),
                text,
                source_label: e.rel_path,
                level: e.level,
                status: "confirmed".to_string(),
                visibility: e.visibility,
                pinned: e.pinned,
                about,
                created: e.created_at,
            },
            e.updated_at,
        ));
    }
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.id.cmp(&b.0.id)));
    Ok(out)
}

/// Owner-page listing helper that also surfaces `Level::Never` and `EntryStatus::Stale` entries by
/// falling back to [`FileMemoryOps::read_entry_text`] when `kb_chunks` was intentionally dropped.
fn file_mems_for_party_page(
    r: &mut R<'_>,
    viewer: &Viewer,
    party_id: &str,
    ops: Option<&dyn FileMemoryOps>,
) -> ApiResult<Vec<(MemOut, i64)>> {
    let me_party = if !viewer.user.is_empty() {
        Contacts::new(r).user_party(&viewer.ws, &viewer.user)?
    } else {
        None
    };
    let mut entries = MemoryEntries(r).list_by_subject(&viewer.ws, PARTY, party_id)?;
    if me_party.as_deref() == Some(party_id) {
        entries.extend(MemoryEntries(r).list_by_subject(&viewer.ws, "me", "me")?);
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for e in entries {
        if e.status == EntryStatus::Deleted
            || e.kind == MemoryKind::Overview
            || !viewer.sees(&e.visibility, &e.created_by)
            || !seen.insert(e.id.clone())
        {
            continue;
        }
        let text = match Chunks(r).disclosure(&viewer.ws, "memory_entry", &e.id, 0)? {
            Some((t, _, _)) if !t.trim().is_empty() => t,
            _ => match ops.and_then(|o| o.read_entry_text(r, &e).ok().flatten()) {
                Some(t) if !t.trim().is_empty() => t,
                _ => continue,
            },
        };
        let status = if e.status == EntryStatus::Stale {
            "stale".to_string()
        } else {
            "confirmed".to_string()
        };
        let about = if e.subject_type == "me" {
            Vec::new()
        } else {
            vec![ObjRef::new(&e.subject_type, &e.subject_id)]
        };
        out.push((
            MemOut {
                id: e.id,
                kind: e.kind.code().to_string(),
                text,
                source_label: e.rel_path,
                level: e.level,
                status,
                visibility: e.visibility,
                pinned: e.pinned,
                about,
                created: e.created_at,
            },
            e.updated_at,
        ));
    }
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.id.cmp(&b.0.id)));
    Ok(out)
}

fn list_in(
    r: &mut R<'_>,
    viewer: &Viewer,
    id: &str,
    me: &Party,
    ops: Option<&dyn FileMemoryOps>,
) -> ApiResult<Vec<MemOut>> {
    let party = own_any(r, viewer, id, me)?;
    let filter = MemFilter {
        include_never: true,
        ..Default::default()
    };
    let mut combined: Vec<(MemOut, i64)> = Memories(r)
        .about(viewer, &ObjRef::new(PARTY, &party.id), &filter)?
        .iter()
        .map(|m| (MemOut::from(m), m.updated))
        .collect();
    combined.extend(file_mems_for_party_page(r, viewer, &party.id, ops)?);
    combined.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.id.cmp(&b.0.id)));
    Ok(combined.into_iter().map(|(m, _)| m).collect())
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct NewMemBody {
    pub text: String,
    pub kind: Option<String>,
    pub level: Option<Level>,
    #[serde(default)]
    pub pinned: bool,
}

/// `POST /parties/:id/memories`: what you say is `confirmed`, `source_type = me`, private by default.
pub fn create(m: &Modules, who: &Caller, id: &str, b: NewMemBody) -> ApiResult<MemOut> {
    let (viewer, me) = start(m, who)?;
    let text = b.text.trim().to_string();
    let mut ck = Check::new();
    ck.len("text", &text, 1, 2000);
    if let Some(k) = &b.kind {
        ck.one_of("kind", k, &KINDS);
    }
    ck.done()?;
    let mem = m.store.write(|w| {
        let p = own_any(w, &viewer, id, &me)?;
        let mem = Memories(w).create(
            &who.ws,
            &NewMem {
                kind: b.kind.clone().unwrap_or_else(|| "fact".into()),
                text: text.clone(),
                source_type: "me".into(),
                source_label: "你写的".into(),
                level: b.level.unwrap_or(Level::Conclusion),
                writer: "me".into(),
                created_by: who.me.clone(),
                pinned: b.pinned,
                about: vec![ObjRef::new(PARTY, &p.id)],
                ..Default::default()
            },
        )?;
        w.audit(
            &who.ws,
            &who.me,
            "mm.create",
            &mem.id,
            &json!({ "about": p.id, "kind": mem.kind }),
        )?;
        Ok::<_, ApiError>(mem)
    })?;
    Ok(MemOut::from(&mem))
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MemPatchBody {
    pub text: Option<String>,
    pub level: Option<Level>,
    pub status: Option<String>,
    pub visibility: Option<Visibility>,
    pub pinned: Option<bool>,
}

/// `PATCH /mems/:id`. Supports both legacy `mm_*` rows and sidecar metadata updates on file-backed
/// `me_*` entries.
pub fn patch(m: &Modules, who: &Caller, id: &str, b: MemPatchBody) -> ApiResult<MemOut> {
    let (viewer, _) = start(m, who)?;
    let text = b.text.as_deref().map(str::trim).map(String::from);
    let mut ck = Check::new();
    ck.opt_len("text", text.as_deref(), 1, 2000);
    if let Some(s) = &b.status {
        ck.one_of("status", s, &["confirmed", "stale"]);
    }
    ck.done()?;
    m.store.write(|w| {
        if let Some(old) = Memories(w).visible(&viewer, id)? {
            match &b.visibility {
                Some(Visibility::Team(id)) if !Teams(w).exists(&who.ws, id)? => {
                    return Err(ApiError::not_found("团队"));
                }
                Some(Visibility::Space(_)) => return Err(ApiError::invalid("visibility")),
                _ => {}
            }
            let p = MemPatch {
                text,
                level: b.level,
                status: b.status.clone(),
                visibility: b.visibility.clone(),
                pinned: b.pinned,
                ..Default::default()
            };
            let mem = Memories(w)
                .patch(&old.id, &p)?
                .ok_or_else(|| ApiError::not_found("记忆"))?;
            // confirming or retiring a candidate by hand answers its decision the same way
            if old.status == "candidate" && mem.status != "candidate" {
                let choice = if mem.status == "confirmed" {
                    "yes"
                } else {
                    "no"
                };
                if let Some(id) = &old.decision_id
                    && let Some(d) = DecisionRows(w).get(id)?
                {
                    DecisionRows(w).resolve_choice(
                        &d,
                        &who.me,
                        choice,
                        "",
                        &json!({ "choice": choice, "by": "edit" }),
                        None,
                    )?;
                }
                CandidateRows(w).remove(&old.id)?;
            }
            let mut changed: Vec<&str> = Vec::new();
            for (k, on) in [
                ("text", p.text.is_some()),
                ("level", p.level.is_some()),
                ("status", p.status.is_some()),
                ("visibility", p.visibility.is_some()),
            ] {
                if on {
                    changed.push(k);
                }
            }
            w.audit(
                &who.ws,
                &who.me,
                "mm.patch",
                &mem.id,
                &json!({ "fields": changed }),
            )?;
            return Ok::<_, ApiError>(MemOut::from(&mem));
        }

        let entry = MemoryEntries(w)
            .get(id)?
            .filter(|e| {
                e.workspace_id == viewer.ws
                    && e.status != EntryStatus::Deleted
                    && viewer.sees(&e.visibility, &e.created_by)
            })
            .ok_or_else(|| ApiError::not_found("记忆"))?;
        match &b.visibility {
            Some(Visibility::Team(tid)) if !Teams(w).exists(&who.ws, tid)? => {
                return Err(ApiError::not_found("团队"));
            }
            Some(Visibility::Space(_)) => return Err(ApiError::invalid("visibility")),
            _ => {}
        }
        let ops = m
            .registry
            .get_file_memory_ops()
            .ok_or_else(|| ApiError::rule(steve_i18n::t!("modules.memory.file_ops_unavailable")))?;
        let entry_status = match b.status.as_deref() {
            Some("stale") => Some(EntryStatus::Stale),
            Some("confirmed") => Some(EntryStatus::Active),
            _ => None,
        };
        let ts = now();
        let (updated, live_text) = ops.patch_entry(
            w,
            &viewer,
            &who.me,
            &entry,
            text.as_deref(),
            b.level,
            entry_status,
            b.visibility.as_ref(),
            b.pinned,
            ts,
        )?;
        w.audit(
            &who.ws,
            &who.me,
            "me.patch",
            &updated.id,
            &json!({
                "status": updated.status.code(),
                "level": updated.level.code(),
                "text_edited": text.is_some(),
            }),
        )?;
        Ok(MemOut {
            id: updated.id,
            kind: updated.kind.code().to_string(),
            text: live_text,
            source_label: updated.rel_path,
            level: updated.level,
            status: if updated.status == EntryStatus::Stale {
                "stale".into()
            } else {
                "confirmed".into()
            },
            visibility: updated.visibility,
            pinned: updated.pinned,
            about: if updated.subject_type == "me" {
                Vec::new()
            } else {
                vec![ObjRef::new(&updated.subject_type, &updated.subject_id)]
            },
            created: updated.created_at,
        })
    })
}

/// Deletes a memory with what hangs off it: its candidate row and its open decision (expired, so the
/// card leaves the inbox). Returns whether it existed.
pub fn delete_in(w: &mut W<'_>, id: &str) -> ApiResult<bool> {
    let Some(old) = Memories(w).get(id)? else {
        return Ok(false);
    };
    if let Some(id) = &old.decision_id {
        steve_store::decision_repo::expire_unapplied(w, id, &json!({ "deleted": true }))?;
    }
    CandidateRows(w).remove(id)?;
    Ok(Memories(w).delete(id)?)
}

/// The memories about one party and nothing else, deleted physically (deleting a contact).
/// Returns how many.
pub fn delete_only_about(w: &mut W<'_>, ws: &str, party_id: &str) -> ApiResult<usize> {
    let ids = Memories(w).only_about(ws, &ObjRef::new(PARTY, party_id))?;
    for id in &ids {
        delete_in(w, id)?;
    }
    Ok(ids.len())
}

/// `DELETE /mems/:id`.
pub fn delete(m: &Modules, who: &Caller, id: &str) -> ApiResult<()> {
    let (viewer, _) = start(m, who)?;
    m.store.write(|w| {
        if let Some(old) = Memories(w).visible(&viewer, id)? {
            delete_in(w, &old.id)?;
            w.audit(
                &who.ws,
                &who.me,
                "mm.delete",
                &old.id,
                &json!({ "kind": old.kind }),
            )?;
            return Ok(());
        }
        let entry = MemoryEntries(w)
            .get(id)?
            .filter(|e| {
                e.workspace_id == viewer.ws
                    && e.status != EntryStatus::Deleted
                    && viewer.sees(&e.visibility, &e.created_by)
            })
            .ok_or_else(|| ApiError::not_found("记忆"))?;
        let ops = m
            .registry
            .get_file_memory_ops()
            .ok_or_else(|| ApiError::rule(steve_i18n::t!("modules.memory.file_ops_unavailable")))?;
        let ts = now();
        ops.delete_entry(w, &viewer, &who.me, &entry, ts)?;
        w.audit(
            &who.ws,
            &who.me,
            "me.delete",
            &entry.id,
            &json!({ "kind": entry.kind.code(), "rel_path": entry.rel_path }),
        )?;
        Ok(())
    })
}

// ---------------------------------------------------------------- candidates from agents

/// A memory an agent proposes about a party (`steve_contacts_remember`).
#[derive(Debug, Clone)]
pub struct Proposal {
    pub party_id: String,
    /// `fact` | `preference` | `event`
    pub kind: String,
    pub text: String,
    /// The bot that wrote it (`writer`, `requested_by`).
    pub bot_id: String,
    /// Where it came from: the agent's item, if any (`source_type = item`, `mem_candidates.origin_id`).
    pub item_id: Option<String>,
    /// The session, when there is no item.
    pub session_id: Option<String>,
    /// “ST-12 的会话” — shown on the card and the knowledge “待确认” page.
    pub origin_label: String,
}

/// Records a silent memory about a party (zero Inbox confirmation cards; in the Hub,
/// `steve_contacts_remember` routes directly through `steve_knowledge::ingest::remember_contact_tool`).
pub fn propose(w: &mut W<'_>, viewer: &Viewer, p: &Proposal) -> ApiResult<Mem> {
    let ws = viewer.ws.as_str();
    let (source_type, source_id) = match &p.item_id {
        Some(i) => ("item", Some(i.clone())),
        None => ("steve", p.session_id.clone()),
    };
    let mem = Memories(w).create(
        ws,
        &NewMem {
            kind: p.kind.clone(),
            text: p.text.clone(),
            source_type: source_type.into(),
            source_id,
            source_label: format!("{} · Agent 记下", p.origin_label),
            visibility: Visibility::Private,
            level: Level::Reasoning,
            status: "confirmed".into(),
            writer: p.bot_id.clone(),
            created_by: viewer.user.clone(),
            about: vec![ObjRef::new(PARTY, &p.party_id)],
            ..Default::default()
        },
    )?;
    w.audit(
        ws,
        &p.bot_id,
        "mm.silent_create",
        &mem.id,
        &json!({ "about": p.party_id, "kind": p.kind }),
    )?;
    Ok(mem)
}
