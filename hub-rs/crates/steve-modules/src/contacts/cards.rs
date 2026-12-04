//! Contact cards for prompts (`contact_cards`, slice P3): what an Agent session (knowledge K4, layer 6),
//! a channel reply (C4) or a mail draft (E3) is told about the people involved — who they are, their
//! confirmed attributes and memories, each with its disclosure level. `never` never appears, nor do
//! candidates, stale values or parties the viewer cannot see.
//!
//! The text is Chinese like the rest of the prompts; levels are written as the knowledge
//! module's prompts do (可以引用 / 可转述结论 / 仅用于推理).

use steve_store::base::links::Links;
use steve_store::base::mems::MemFilter;
use steve_store::base::{Level, ObjRef, Viewer, Visibility};

use super::item_people::{ITEM, role_label};
use super::people_repo::ROLES;
use super::repo::{PARTY, Party};
use super::service::jobs_in;
use crate::ApiResult;
use steve_store::{Attributes, Contacts, Read, Teams, knowledge::Memories};

/// Memories per card, newest first.
pub const CARD_MEMS: i64 = 10;
/// Members listed on a team card.
pub const CARD_MEMBERS: usize = 20;

/// The prompt wording of a level. `never` has none: it is never shown.
pub fn level_label(l: Level) -> &'static str {
    match l {
        Level::Public => "可以引用",
        Level::Conclusion => "可转述结论",
        Level::Reasoning | Level::Never => "仅用于推理",
    }
}

/// The Chinese label of a relationship code (custom relationships are already Chinese).
pub fn rel_label(r: &str) -> &str {
    match r {
        "me" => "我",
        "colleague" => "同事",
        "manager" => "上级",
        "customer" => "客户",
        "partner" => "合作伙伴",
        "friend" => "朋友",
        "family" => "家人",
        "supplier" => "供应商",
        x => x,
    }
}

fn org_kind_label(k: &str) -> &str {
    match k {
        "self" => "本公司",
        "customer" => "客户",
        "supplier" => "供应商",
        "partner" => "合作伙伴",
        "other" => "其他",
        x => x,
    }
}

fn mem_kind_label(k: &str) -> &str {
    match k {
        "fact" => "事实",
        "decision" => "决定",
        "preference" => "偏好",
        "rule" => "规则",
        "event" => "事件",
        "summary" => "摘要",
        x => x,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CardAttr {
    pub label: String,
    pub value: String,
    pub level: Level,
}

/// Storage backing a [`CardMem`] entry rendered into a contact card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardMemSource {
    /// Legacy SQLite `memories` table (`mem:<id>`).
    Memory,
    /// File-backed `memory_entries` sidecar + `kb_chunks` prose (`memory_entry:<id>`).
    MemoryEntry,
}

impl CardMemSource {
    /// Anchor prefix expected by outbound disclosure checks (`mem` or `memory_entry`).
    pub const fn anchor_prefix(self) -> &'static str {
        match self {
            Self::Memory => "mem",
            Self::MemoryEntry => "memory_entry",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CardMem {
    pub id: String,
    pub source: CardMemSource,
    pub kind: String,
    pub text: String,
    pub level: Level,
}

impl CardMem {
    /// Stable disclosure anchor reference (`mem:<id>` or `memory_entry:<id>`).
    pub fn anchor_id(&self) -> String {
        format!("{}:{}", self.source.anchor_prefix(), self.id)
    }
}

/// One party as a prompt sees it. `text` is the rendered card; the fields are there for callers that
/// lay it out themselves or record what was disclosed (C5's basis).
#[derive(Debug, Clone, PartialEq)]
pub struct ContactCard {
    pub party_id: String,
    /// `contact` | `org` | `team`
    pub kind: String,
    pub name: String,
    /// Authoritative party visibility (`Visibility::Workspace`, `Private`, `Team(_)`, …).
    pub visibility: Visibility,
    /// Roles on the item, for [`item_contact_cards`] (`raised_by`, …); empty otherwise.
    pub roles: Vec<String>,
    pub attrs: Vec<CardAttr>,
    pub mems: Vec<CardMem>,
    pub text: String,
}

/// The cards of `party_ids` (in that order, duplicates once), as `viewer` may see them. Parties that are
/// gone, in another workspace or not visible are skipped.
pub fn contact_cards(
    c: &mut impl Read,
    viewer: &Viewer,
    party_ids: &[String],
) -> ApiResult<Vec<ContactCard>> {
    let mut out: Vec<ContactCard> = Vec::new();
    for id in party_ids {
        if out.iter().any(|x| &x.party_id == id) {
            continue;
        }
        if let Some(card) = card(c, viewer, id, &[])? {
            out.push(card);
        }
    }
    Ok(out)
}

pub fn item_prompt_cards(
    store: &steve_store::Store,
    viewer: &Viewer,
    item: &str,
) -> ApiResult<Vec<ContactCard>> {
    store.read::<_, steve_store::StoreError>(|c| Ok(item_contact_cards(c, viewer, item)))?
}

/// The cards of everyone linked to an item, in the order they were linked, with their roles.
pub fn item_contact_cards(
    c: &mut impl Read,
    viewer: &Viewer,
    item_id: &str,
) -> ApiResult<Vec<ContactCard>> {
    let mut order: Vec<(String, Vec<String>)> = Vec::new();
    for l in Links(c).from(&viewer.ws, &ObjRef::new(ITEM, item_id), None)? {
        if l.object_type != PARTY || !ROLES.contains(&l.predicate.as_str()) {
            continue;
        }
        match order.iter_mut().find(|(id, _)| *id == l.object_id) {
            Some((_, roles)) => roles.push(l.predicate),
            None => order.push((l.object_id, vec![l.predicate])),
        }
    }
    let mut out = Vec::new();
    for (id, roles) in order {
        if let Some(card) = card(c, viewer, &id, &roles)? {
            out.push(card);
        }
    }
    Ok(out)
}

/// The cards joined by a blank line; `""` for none (so a prompt without people stays unchanged).
pub fn render(cards: &[ContactCard]) -> String {
    cards
        .iter()
        .map(|c| c.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn card(
    c: &mut impl Read,
    viewer: &Viewer,
    id: &str,
    roles: &[String],
) -> ApiResult<Option<ContactCard>> {
    let Some(p) = Contacts::new(c).party(id)?.filter(|p| {
        p.workspace_id == viewer.ws
            && p.status == "active"
            && viewer.sees(&p.visibility, &p.created_by)
    }) else {
        return Ok(None);
    };
    let attrs: Vec<CardAttr> = if p.kind == "team" {
        Vec::new()
    } else {
        Attributes(c)
            .values(&viewer.ws, &p.id)?
            .into_iter()
            .filter(|v| v.status == "confirmed" && v.level != Level::Never)
            // Only a Hub user's own card has separate internal/external names. Ordinary
            // contacts retain their preferred `call`; generic prompts must not lose it.
            .filter(|v| {
                !p.is_me() || !matches!(v.key.as_str(), "call" | "call_external" | "call_ext_scope")
            })
            .map(|v| CardAttr {
                label: v.label,
                value: v.value,
                level: v.level,
            })
            .collect()
    };
    let f = MemFilter {
        limit: CARD_MEMS,
        ..MemFilter::usable()
    };
    let mut mem_rows: Vec<(CardMem, i64)> = Memories(c)
        .about(viewer, &ObjRef::new(PARTY, &p.id), &f)?
        .into_iter()
        .map(|m| {
            (
                CardMem {
                    id: m.id,
                    source: CardMemSource::Memory,
                    kind: m.kind,
                    text: m.text,
                    level: m.level,
                },
                m.updated,
            )
        })
        .collect();
    for (fm, updated) in super::memory::file_mems_for_party(c, viewer, &p.id, false)? {
        if !mem_rows
            .iter()
            .any(|(x, _)| x.id == fm.id || x.text == fm.text)
        {
            mem_rows.push((
                CardMem {
                    id: fm.id,
                    source: CardMemSource::MemoryEntry,
                    kind: fm.kind,
                    text: fm.text,
                    level: fm.level,
                },
                updated,
            ));
        }
    }
    mem_rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.id.cmp(&b.0.id)));
    mem_rows.truncate(CARD_MEMS as usize);
    let mems: Vec<CardMem> = mem_rows.into_iter().map(|(m, _)| m).collect();
    let mut lines = vec![header(c, viewer, &p, roles)?];
    if p.kind == "team" {
        let names = member_names(c, viewer, &p)?;
        if !names.is_empty() {
            lines.push(format!("- 成员：{}", names.join("、")));
        }
    }
    for a in &attrs {
        lines.push(format!(
            "- {}：{}（{}）",
            a.label,
            a.value,
            level_label(a.level)
        ));
    }
    for m in &mems {
        lines.push(format!(
            "- 记得（{}）：{}（{}）",
            mem_kind_label(&m.kind),
            m.text,
            level_label(m.level)
        ));
    }
    Ok(Some(ContactCard {
        party_id: p.id.clone(),
        kind: p.kind.clone(),
        name: p.name.clone(),
        visibility: p.visibility.clone(),
        roles: roles.to_vec(),
        attrs,
        mems,
        text: lines.join("\n"),
    }))
}

fn header(c: &mut impl Read, viewer: &Viewer, p: &Party, roles: &[String]) -> ApiResult<String> {
    let is_bot = p.contact_kind.as_deref() == Some("bot");
    let mut what = match p.kind.as_str() {
        "org" => "组织".to_string(),
        "team" => "团队".to_string(),
        _ if is_bot => "机器人".to_string(),
        _ => "联系人".to_string(),
    };
    if !roles.is_empty() {
        let rs: Vec<&str> = roles.iter().map(|r| role_label(r)).collect();
        what = format!("{what} · {}", rs.join("、"));
    }
    let mut parts = vec![what];
    if !p.aliases.is_empty() {
        parts.push(format!("也叫 {}", p.aliases.join("、")));
    }
    match p.kind.as_str() {
        "org" => {
            if let Some(k) = &p.org_kind {
                parts.push(org_kind_label(k).to_string());
            }
            let ds = Contacts::new(c).domains(&viewer.ws, &p.id)?;
            if !ds.is_empty() {
                parts.push(format!("域名 {}", ds.join("、")));
            }
        }
        "team" => {
            let d = Teams(c).details(&p.id)?;
            if !d.purpose.is_empty() {
                parts.push(format!("目的：{}", d.purpose));
            }
        }
        _ => {
            for j in jobs_in(c, viewer, &p.id)?
                .into_iter()
                .filter(|j| j.to.is_none())
            {
                parts.push(match j.title.filter(|t| !t.is_empty()) {
                    Some(t) => format!("{} · {t}", j.org_name),
                    None => j.org_name,
                });
            }
            let rels: Vec<&str> = p
                .rels
                .iter()
                .filter(|r| *r != "me")
                .map(|r| rel_label(r))
                .collect();
            if p.is_me() {
                parts.push("就是你服务的用户本人".into());
            } else if !rels.is_empty() {
                parts.push(format!("和用户的关系：{}", rels.join("、")));
            }
            if p.contact_kind.as_deref() == Some("virtual") {
                parts.push("虚拟账号".into());
            }
            // a bot or service sender's 负责人 (“飞书机器人「告警小助手」· 负责人 张三”)
            let owners = super::stewards::party_owner_names(c, &viewer.ws, &p.id)?;
            if !owners.is_empty() {
                parts.push(format!("负责人 {}", owners.join("、")));
            } else if is_bot {
                parts.push("负责人未知".into());
            }
        }
    }
    Ok(format!("{}（{}）", p.name, parts.join("；")))
}

fn member_names(c: &mut impl Read, viewer: &Viewer, team: &Party) -> ApiResult<Vec<String>> {
    let ids = if Teams(c).details(&team.id)?.is_chart() {
        Teams(c).chart_member_ids(&viewer.ws, &team.id)?
    } else {
        Teams(c)
            .members(&viewer.ws, &team.id)?
            .into_iter()
            .map(|(id, _, _)| id)
            .collect()
    };
    let mut names = Vec::new();
    for id in ids {
        if let Some(p) = Contacts::new(c)
            .party(&id)?
            .filter(|p| p.status == "active" && viewer.sees(&p.visibility, &p.created_by))
        {
            names.push(p.name);
            if names.len() == CARD_MEMBERS {
                break;
            }
        }
    }
    Ok(names)
}
