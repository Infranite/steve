//! Completing an identity after it was identified: what a provider tells later
//! about an account — a name, more handles, an email, an avatar, the organization (tenant) — is
//! written back here, and the account's person is settled without asking when the evidence is good:
//!
//! - a name fills the account's empty `display_name` and the person's name while that is still empty
//!   or a raw handle (`ou_…`); a name you set is never overwritten;
//! - an unconfirmed person who now has a name from the provider becomes a real contact (the directory
//!   or the chat member list is an exact source);
//! - a handle or email that already belongs to someone else is strong evidence: the two people are
//!   merged (the unconfirmed one into the other), never the other way round for two real people;
//! - the organization is linked with a `works_at` job when the person has none yet.
//!
//! Every change of a person goes through a revision whose `after` carries `"source": "sync"`, so the
//! change log tells it from your own edits. [`tenant_org`] maps a provider's organization key
//! (Feishu `tenant_key`, handle family `feishu_tenant`) to an organization party.

use std::sync::Arc;

use serde::Serialize;
use serde_json::{Map, Value, json};
use steve_store::base::links::{LinkKey, Links, NewLink};
use steve_store::base::{ObjRef, Viewer};
use steve_store::{Accounts, Read, W};

use super::identify::ExtraHandle;
use super::repo::{self, AccountPatch};
use super::service::{self as svc, Record, account_event, own_system, party_changed};
use crate::contacts::PartyHooks;
use crate::contacts::repo::{NewParty, PARTY, Party, PartyPatch};
use crate::contacts::service::ensure_self_org;
use crate::{ApiError, ApiResult};

/// The accounts system of legacy Feishu organization keys (`tenant_key`).
pub const TENANT_SYSTEM: &str = "feishu_tenant";
/// The platform-agnostic accounts system for `channel.v2` enterprise organization tenants.
pub const CHANNEL_TENANT_SYSTEM: &str = "channel_tenant";
/// The name of an external organization nothing names yet, before the space it was seen in.
pub const EXTERNAL_ORG: &str = "外部组织";

/// What a provider told about one account.
#[derive(Debug, Clone, Default)]
pub struct Enrichment {
    pub name: Option<String>,
    /// More handles of the same identity (Feishu: the `union_id`, valid everywhere, and the `open_id`
    /// of one app, valid under its connection).
    pub handles: Vec<ExtraHandle>,
    pub email: Option<String>,
    pub avatar_url: Option<String>,
    /// The organization party the person belongs to ([`tenant_org`]).
    pub org_id: Option<String>,
    /// Department path at that organization (“基础架构 / 存储 / NoSQL”).
    pub dept: Option<String>,
    /// Job title at that organization (Feishu `job_title`).
    pub title: Option<String>,
    /// Found in the own organization's directory (`source = sync`); otherwise the name came from a
    /// chat (`source = chat`).
    pub directory: bool,
    /// Optional provenance label for newly added cross-app email accounts (defaults to generic
    /// directory sync when omitted).
    pub source_label: Option<String>,
}

/// What [`enrich`] changed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Enriched {
    /// The account got its display name.
    pub account_named: bool,
    /// The person was renamed from a raw handle.
    pub renamed: bool,
    /// The person went from unconfirmed to real.
    pub promoted: bool,
    /// Merged by strong evidence: the person it now belongs to.
    pub merged_into: Option<String>,
    /// A `works_at` job was added.
    pub org_linked: bool,
    /// An empty title or department of their job was filled.
    pub job_filled: bool,
    /// The email became one of their mail accounts.
    pub email_added: bool,
    /// The current owner after all of it.
    pub party_id: String,
}

/// Valid characters for an `ext_ws` realm segment (`[a-z0-9._-]`, 1–64 bytes).
const MAX_REALM_LEN: usize = 64;

/// Minimum length of the opaque suffix after a short provider prefix (`ou_`, `on_`, `cli_`, …).
const MIN_OPAQUE_SUFFIX_LEN: usize = 6;

/// Extracts `<realm>` from a qualified `ext_ws` handle (`<realm>:id:<value>` or
/// `<realm>:stable:<value>`).
pub fn ext_ws_realm(handle: &str) -> Option<&str> {
    let (realm, rest) = handle.trim().split_once(':')?;
    let (kind, value) = rest.split_once(':')?;
    if matches!(kind, "id" | "stable")
        && (1..=MAX_REALM_LEN).contains(&realm.len())
        && !value.is_empty()
        && !value.chars().any(char::is_whitespace)
        && realm.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
    {
        Some(realm)
    } else {
        None
    }
}

/// Returns `true` when `n` is a structured multi-segment platform identifier such as
/// `union:<id>`, `tenant:<t>:uid:<id>`, or `app:<app>:open:<id>`.
fn is_qualified_platform_id(n: &str) -> bool {
    if n.chars().any(char::is_whitespace) {
        return false;
    }
    if let Some(rest) = n.strip_prefix("union:") {
        return !rest.is_empty();
    }
    if let Some(rest) = n.strip_prefix("tenant:") {
        return rest
            .split_once(":uid:")
            .is_some_and(|(t, u)| !t.is_empty() && !u.is_empty());
    }
    if let Some(rest) = n.strip_prefix("app:") {
        return rest
            .split_once(":open:")
            .is_some_and(|(a, o)| !a.is_empty() && !o.is_empty());
    }
    false
}

/// Is `name` what identification falls back to when it knows no name: empty, a provider id
/// (`ou_…`, `on_…`, `cli_…`, `oc_…`), a qualified external handle (`<realm>:id:…`,
/// `<realm>:stable:…`), or a canonical scoped id (`union:…`, `tenant:…:uid:…`, `app:…:open:…`)
/// rather than something a person would call themselves?
pub fn looks_like_handle(name: &str) -> bool {
    let n = name.trim();
    if n.is_empty() {
        return true;
    }
    if ext_ws_realm(n).is_some() || is_qualified_platform_id(n) {
        return true;
    }
    let Some((prefix, rest)) = n.split_once('_') else {
        return false;
    };
    matches!(prefix, "ou" | "on" | "cli" | "oc" | "u" | "uid")
        && rest.len() >= MIN_OPAQUE_SUFFIX_LEN
        && rest.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Account handle families whose handles are opaque platform/machine identifiers rather than
/// human-readable addresses or usernames.
const OPAQUE_HANDLE_FAMILIES: [&str; 6] = [
    "ext_ws",
    "channel_tenant",
    "feishu_user",
    "feishu_app",
    "feishu_tenant",
    "slack_user",
];

/// Account handle families whose handles are inherently human-readable (addresses, phone numbers,
/// usernames, masked card numbers).
const READABLE_HANDLE_FAMILIES: [&str; 4] = ["email", "phone", "github_user", "card"];

/// Returns `true` when `handle` in `family` is an opaque platform/machine identifier that should
/// be collapsed into details rather than displayed as the primary value on people pages.
pub fn is_opaque_handle(family: &str, handle: &str) -> bool {
    let trimmed = handle.trim();
    if trimmed.is_empty() {
        return true;
    }
    if READABLE_HANDLE_FAMILIES.contains(&family) {
        return false;
    }
    if OPAQUE_HANDLE_FAMILIES.contains(&family) {
        return true;
    }
    looks_like_handle(trimmed)
}

fn clip(s: &str, n: usize) -> String {
    s.trim().chars().take(n).collect()
}

/// Returns `true` when `name` is empty, matches a raw provider/ext_ws handle pattern, equals any
/// handle in `handles` (case-insensitively), or equals the `:value` tail after the last `:` of a
/// qualified handle such as `realm:id:value`.
pub fn matches_raw_handle<'a>(name: &str, handles: impl IntoIterator<Item = &'a str>) -> bool {
    if looks_like_handle(name) {
        return true;
    }
    let name = name.trim();
    handles.into_iter().any(|raw| {
        let h = raw.trim();
        !h.is_empty()
            && (h.eq_ignore_ascii_case(name)
                || h.rsplit_once(':')
                    .is_some_and(|(_, v)| !v.is_empty() && v.eq_ignore_ascii_case(name)))
    })
}

/// A name equal to one of the account's handles, or to a handle's value (what follows its last
/// `:` in a qualified handle such as `realm:id:value`), is a raw handle too.
fn is_raw(c: &mut impl Read, name: &str, account: &str) -> ApiResult<bool> {
    if looks_like_handle(name) {
        return Ok(true);
    }
    let handles = Accounts(c).handles_of(account)?;
    Ok(matches_raw_handle(
        name,
        handles.iter().map(|(h, _)| h.as_str()),
    ))
}

/// Revises a person with `"source": "sync"` in the change log.
fn revise(
    tx: &mut W<'_>,
    p: &Party,
    patch: &PartyPatch,
    before: Map<String, Value>,
    after: Map<String, Value>,
    actor: &str,
) -> ApiResult<()> {
    let mut after = after;
    after.insert("source".into(), json!("sync"));
    crate::contacts::service::revise(
        tx,
        p,
        patch,
        Value::Object(before),
        Value::Object(after),
        actor,
    )
}

struct Enriching<'a, 'tx> {
    tx: &'a mut W<'tx>,
    hooks: &'a [Arc<dyn PartyHooks>],
    ws: &'a str,
    actor: &'a str,
    viewer: &'a Viewer,
    acc: &'a repo::Account,
    system: &'a repo::System,
    enrichment: &'a Enrichment,
}

impl Enriching<'_, '_> {
    fn merge_owners(&mut self, party: &mut Party, out: &mut Enriched) -> ApiResult<()> {
        let tx = &mut *self.tx;
        let hooks = self.hooks;
        let ws = self.ws;
        let actor = self.actor;
        let viewer = self.viewer;
        let acc = self.acc;
        let system = self.system;
        let e = self.enrichment;
        // 1. strong evidence: a handle or an email someone already has
        let mut owners: Vec<String> = Vec::new();
        for h in &e.handles {
            let handle = h.handle.trim();
            if handle.is_empty() {
                continue;
            }
            match Accounts(tx).by_handle(ws, &system.family, handle)? {
                Some(other) if other != acc.id => owners.push(other),
                Some(_) => {}
                None => {
                    Accounts(tx).add_handle(
                        ws,
                        &system.family,
                        handle,
                        &acc.id,
                        h.connection_id.as_deref(),
                    )?;
                }
            }
        }
        if let Some(mail) = e
            .email
            .as_deref()
            .map(str::trim)
            .filter(|m| m.contains('@'))
        {
            let ms = own_system(tx, ws, "mail")?;
            if let Some(h) = svc::normalize(&ms, mail)
                && let Some(other) = Accounts(tx).by_handle(ws, &ms.family, &h.handle)?
            {
                owners.push(other);
            }
        }
        for other in owners {
            let Some(oa) = Accounts(tx).get(&other)? else {
                continue;
            };
            let Some(op) = tx
                .contacts()
                .current_party(&oa.party_id)?
                .filter(|p| p.status == "active" && p.kind == "contact")
            else {
                continue;
            };
            if op.id == party.id {
                continue;
            }
            let mine_unconfirmed = party.contact_kind.as_deref() == Some("unconfirmed");
            let theirs_unconfirmed = op.contact_kind.as_deref() == Some("unconfirmed");
            // the unconfirmed one goes into the known one; two known people are for you to judge
            let (from, into) = if mine_unconfirmed && !party.is_me() {
                (party.id.clone(), op.id.clone())
            } else if theirs_unconfirmed && !op.is_me() {
                (op.id.clone(), party.id.clone())
            } else {
                continue;
            };
            if !viewer.sees(&op.visibility, &op.created_by) {
                continue;
            }
            crate::contacts::merge::merge_tx(tx, hooks, &viewer, actor, &from, &into)?;
            out.merged_into = Some(into.clone());
            *party = tx
                .contacts()
                .party(&into)?
                .ok_or_else(|| ApiError::not_found("联系人"))?;
        }
        out.party_id = party.id.clone();

        Ok(())
    }

    fn name(&mut self, party: &Party, out: &mut Enriched) -> ApiResult<Option<String>> {
        let tx = &mut *self.tx;
        let ws = self.ws;
        let actor = self.actor;
        let acc = self.acc;
        let e = self.enrichment;
        // 2. the name
        let name = e
            .name
            .as_deref()
            .map(|n| clip(n, 80))
            .filter(|n| !n.is_empty() && !looks_like_handle(n));
        if let Some(n) = &name
            && is_raw(tx, &acc.display_name, &acc.id)?
            && acc.display_name != *n
        {
            Accounts(tx).update(
                &acc.id,
                &AccountPatch {
                    display_name: Some(n.clone()),
                    ..AccountPatch::default()
                },
                None,
            )?;
            tx.emit(account_event(ws, &acc.id));
            out.account_named = true;
        }
        let mut patch = PartyPatch::default();
        let (mut before, mut after) = (Map::new(), Map::new());
        if let Some(n) = &name
            && !party.is_me()
            && is_raw(tx, &party.name, &acc.id)?
            && !crate::contacts::profile::name_edited(tx, ws, &party.id)?
        {
            before.insert("name".into(), json!(party.name));
            after.insert("name".into(), json!(n));
            patch.name = Some(n.clone());
            out.renamed = true;
        }
        let named = name.is_some() || !looks_like_handle(&party.name);
        if party.contact_kind.as_deref() == Some("unconfirmed") && named && name.is_some() {
            before.insert("kind".into(), json!("unconfirmed"));
            after.insert("kind".into(), json!("real"));
            patch.contact_kind = Some("real".into());
            out.promoted = true;
        }
        if !after.is_empty() {
            revise(tx, &party, &patch, before, after, actor)?;
            if out.promoted {
                let src = if e.directory { "sync" } else { "chat" };
                tx.contacts().set_source(&party.id, src)?;
            }
        }

        Ok(name)
    }

    fn avatar(&mut self, party: &Party) -> ApiResult<()> {
        let tx = &mut *self.tx;
        let e = self.enrichment;
        // 3. avatar, when the person has none
        if let Some(url) = e
            .avatar_url
            .as_deref()
            .map(str::trim)
            .filter(|u| u.starts_with("https://"))
            && party.avatar.get("url").is_none()
        {
            let mut av = party.avatar.as_object().cloned().unwrap_or_default();
            av.insert("url".into(), json!(url));
            tx.contacts().set_avatar(&party.id, &Value::Object(av))?;
        }

        Ok(())
    }

    fn job(&mut self, party: &Party, out: &mut Enriched) -> ApiResult<()> {
        let tx = &mut *self.tx;
        let ws = self.ws;
        let e = self.enrichment;
        // 4. the organization, when the person works nowhere yet
        if let Some(org) = &e.org_id
            && *org != party.id
        {
            let open = Links(tx)
                .from(ws, &ObjRef::new(PARTY, &party.id), Some("works_at"))?
                .into_iter()
                .any(|l| l.props.get("to").is_none_or(Value::is_null));
            let key = LinkKey {
                subject: ObjRef::new(PARTY, &party.id),
                predicate: "works_at".into(),
                object: ObjRef::new(PARTY, org),
            };
            let title = e
                .title
                .as_deref()
                .map(|t| clip(t, 80))
                .filter(|t| !t.is_empty());
            let dept = e
                .dept
                .as_deref()
                .map(|t| clip(t, 80))
                .filter(|t| !t.is_empty());
            match Links(tx).get(ws, &key)? {
                None if !open => {
                    let mut l = NewLink::new(
                        key.subject,
                        "works_at",
                        key.object,
                        if e.directory { "sync" } else { "infer" },
                    );
                    l.props = json!({ "title": title, "dept": dept, "from": null, "to": null });
                    out.org_linked = Links(tx).add(ws, &l)?;
                }
                // a job Steve recorded there: fill what is empty, never what you set
                Some(l) if l.source != "manual" && l.props.get("to").is_none_or(Value::is_null) => {
                    let manual = crate::contacts::profile::job_manual_fields(
                        tx, ws, &party.id, org, &l.props,
                    )?;
                    let mut props = if l.props.is_object() {
                        l.props.clone()
                    } else {
                        json!({})
                    };
                    for (k, v) in [("title", &title), ("dept", &dept)] {
                        let empty = props[k].as_str().is_none_or(|x| x.trim().is_empty());
                        if let Some(v) = v
                            && empty
                            && !manual.iter().any(|m| m == k)
                        {
                            props[k] = json!(v);
                        }
                    }
                    if props != l.props {
                        out.job_filled = Links(tx).set_props(ws, &key, &props)?;
                    }
                }
                _ => {}
            }
        }

        Ok(())
    }

    fn email(&mut self, party: &Party, name: &Option<String>, out: &mut Enriched) -> ApiResult<()> {
        let tx = &mut *self.tx;
        let ws = self.ws;
        let actor = self.actor;
        let viewer = self.viewer;
        let e = self.enrichment;
        // 5. the email, as one of their mail accounts, when nobody has it yet
        if let Some(mail) = e
            .email
            .as_deref()
            .map(str::trim)
            .filter(|m| m.contains('@') && m.len() <= 254)
            && out.merged_into.is_none()
        {
            let ms = own_system(tx, ws, "mail")?;
            if let Some(h) = svc::normalize(&ms, mail)
                && Accounts(tx).by_handle(ws, &ms.family, &h.handle)?.is_none()
            {
                svc::record(
                    tx,
                    &viewer,
                    actor,
                    &Record {
                        system_id: ms.id.clone(),
                        party_id: party.id.clone(),
                        kind: "work_email".into(),
                        handle: mail.to_string(),
                        // the person's name as of now (renamed just above, or as it was)
                        display_name: name
                            .clone()
                            .filter(|_| out.renamed)
                            .unwrap_or_else(|| party.name.clone()),
                        verified: e.directory,
                        confidence: if e.directory { 1.0 } else { 0.8 },
                        source: "sync".into(),
                        source_label: e
                            .source_label
                            .clone()
                            .unwrap_or_else(|| "飞书通讯录".into()),
                    },
                )?;
                out.email_added = true;
            }
        }

        Ok(())
    }
}

/// Applies `e` to account `account_id` of `ws` on behalf of `actor` (the connection's owner).
/// `hooks` are the contacts ports' party hooks (merging moves accounts through them).
pub fn enrich(
    tx: &mut W<'_>,
    hooks: &[Arc<dyn PartyHooks>],
    ws: &str,
    actor: &str,
    account_id: &str,
    e: &Enrichment,
) -> ApiResult<Enriched> {
    let acc = Accounts(tx)
        .get(account_id)?
        .ok_or_else(|| ApiError::not_found("账号"))?;
    let system = own_system(tx, ws, &acc.system_id)?;
    let mut party = tx
        .contacts()
        .current_party(&acc.party_id)?
        .ok_or_else(|| ApiError::not_found("联系人"))?;
    let mut out = Enriched {
        party_id: party.id.clone(),
        ..Enriched::default()
    };
    if party.kind != "contact" || party.status != "active" {
        return Ok(out);
    }
    let viewer = Viewer::bare(ws, actor);

    let mut run = Enriching {
        tx,
        hooks,
        ws,
        actor,
        viewer: &viewer,
        acc: &acc,
        system: &system,
        enrichment: e,
    };
    run.merge_owners(&mut party, &mut out)?;
    let name = run.name(&party, &mut out)?;
    run.avatar(&party)?;
    run.job(&party, &mut out)?;
    run.email(&party, &name, &mut out)?;

    if out.renamed
        || out.promoted
        || out.org_linked
        || out.job_filled
        || out.email_added
        || out.merged_into.is_some()
        || out.account_named
    {
        tx.emit(party_changed(ws, &party.id));
    }
    Ok(out)
}

/// What is known about one organization key.
#[derive(Debug, Clone, Default)]
pub struct TenantHint {
    /// The provider's organization key (`tenant_key`).
    pub key: String,
    /// It is the workspace's own organization (the connection's tenant).
    pub own: bool,
    /// Its name, when the provider gives one.
    pub name: Option<String>,
    /// Where it was seen (a group's name), for the placeholder name “外部组织（<where> 里的成员）”.
    pub seen_in: Option<String>,
}

/// The organization party of a tenant, created when new: the own organization for the own tenant,
/// otherwise one organization per tenant named after what is known. A placeholder name is replaced
/// by a real one later, a name you gave is kept.
pub fn tenant_org(tx: &mut W<'_>, ws: &str, actor: &str, t: &TenantHint) -> ApiResult<String> {
    let source_label = if t.own {
        "本公司的飞书租户"
    } else {
        "飞书外部租户"
    };
    tenant_org_in_system(
        tx,
        ws,
        actor,
        TENANT_SYSTEM,
        "飞书租户",
        source_label,
        t,
        &[],
    )
}

/// Platform-agnostic organization party resolution for any enterprise tenant system (such as
/// [`CHANNEL_TENANT_SYSTEM`] for `channel.v2`).
///
/// Ensures `system_id` is declared, resolves or creates the org party (reusing the workspace's own
/// organization when `t.own == true`), updates placeholder names without overwriting human-edited
/// names, and merges normalized `verified_domains` onto the org party.
#[allow(clippy::too_many_arguments)]
pub fn tenant_org_in_system(
    tx: &mut W<'_>,
    ws: &str,
    actor: &str,
    system_id: &str,
    system_label: &str,
    source_label: &str,
    t: &TenantHint,
    verified_domains: &[String],
) -> ApiResult<String> {
    let key = t.key.trim();
    if key.is_empty() {
        return Err(ApiError::invalid("tenant_key"));
    }
    svc::ensure_seeds(tx, ws)?;
    if steve_store::Systems(tx).get(ws, system_id)?.is_none() {
        steve_store::Systems(tx).upsert_declared(
            system_id,
            system_label,
            "channel_v2",
            steve_store::now(),
        )?;
    }
    let system = own_system(tx, ws, system_id)?;
    let name = t
        .name
        .as_deref()
        .map(|n| clip(n, 80))
        .filter(|n| !n.is_empty());
    let org_id = if let Some(a) = Accounts(tx).by_handle(ws, &system.family, key)?
        && let Some(acc) = Accounts(tx).get(&a)?
        && let Some(p) = tx
            .contacts()
            .current_party(&acc.party_id)?
            .filter(|p| p.status == "active")
    {
        if let Some(n) = &name
            && p.name != *n
            && placeholder(tx, ws, &p)?
        {
            let mut before = Map::new();
            let mut after = Map::new();
            before.insert("name".into(), json!(p.name));
            after.insert("name".into(), json!(n));
            revise(
                tx,
                &p,
                &PartyPatch {
                    name: Some(n.clone()),
                    ..PartyPatch::default()
                },
                before,
                after,
                actor,
            )?;
            tx.emit(party_changed(ws, &p.id));
        }
        p.id
    } else {
        let org = if t.own {
            let o = ensure_self_org(tx, ws, actor)?;
            if let Some(n) = &name
                && o.name != *n
                && placeholder(tx, ws, &o)?
            {
                let mut before = Map::new();
                let mut after = Map::new();
                before.insert("name".into(), json!(o.name));
                after.insert("name".into(), json!(n));
                revise(
                    tx,
                    &o,
                    &PartyPatch {
                        name: Some(n.clone()),
                        ..PartyPatch::default()
                    },
                    before,
                    after,
                    actor,
                )?;
            }
            o
        } else {
            new_external_tenant(tx, ws, actor, key, t, &name)?
        };
        let viewer = Viewer::bare(ws, actor);
        svc::record(
            tx,
            &viewer,
            actor,
            &Record {
                system_id: system.id.clone(),
                party_id: org.id.clone(),
                kind: "other".into(),
                handle: key.to_string(),
                display_name: name.unwrap_or_default(),
                verified: true,
                confidence: 1.0,
                source: "sync".into(),
                source_label: source_label.to_owned(),
            },
        )?;
        tx.emit(party_changed(ws, &org.id));
        org.id
    };

    if !verified_domains.is_empty() {
        let mut merged = tx.contacts().domains(ws, &org_id)?;
        let mut changed = false;
        for raw in verified_domains {
            let d = raw.trim().to_ascii_lowercase();
            if !d.is_empty() && !merged.iter().any(|existing| existing == &d) {
                merged.push(d);
                changed = true;
            }
        }
        if changed {
            tx.contacts().set_domains(ws, &org_id, &merged)?;
            tx.emit(party_changed(ws, &org_id));
        }
    }

    Ok(org_id)
}

/// A name nobody chose: Steve's “外部组织…” placeholder or the own organization still named after the
/// workspace — and never one a person set, whatever it says ([`crate::contacts::profile::org_name`]).
fn placeholder(tx: &mut W<'_>, ws: &str, p: &Party) -> ApiResult<bool> {
    crate::contacts::profile::org_name_replaceable(tx, ws, p)
}

fn new_external_tenant(
    tx: &mut W<'_>,
    ws: &str,
    actor: &str,
    key: &str,
    t: &TenantHint,
    name: &Option<String>,
) -> ApiResult<Party> {
    let n = name.clone().unwrap_or_else(|| match &t.seen_in {
        Some(w) if !w.trim().is_empty() => {
            format!("{EXTERNAL_ORG}（{} 里的成员）", clip(w, 40))
        }
        _ => EXTERNAL_ORG.to_string(),
    });
    let mut p = NewParty::new("org", &n, actor);
    p.source = "sync".into();
    p.source_ref = Some(key.to_string());
    let o = tx.contacts().insert(ws, &p)?;
    tx.audit(
        ws,
        actor,
        "party.create",
        &o.id,
        &json!({ "type": "org", "tenant": key }),
    )?;
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::{ext_ws_realm, is_opaque_handle, looks_like_handle};

    #[test]
    fn raw_handles() {
        assert!(looks_like_handle(""));
        assert!(looks_like_handle("ou_082e2586aa11"));
        assert!(looks_like_handle("on_57d81faa093cd4bd01372f0f4cb0c665"));
        assert!(looks_like_handle("cli_9a30915c503cd108"));
        assert!(looks_like_handle("lark-1:id:7308551234"));
        assert!(looks_like_handle("lark-conn-1:id:7308551234"));
        assert!(looks_like_handle("acme:stable:u_7"));
        assert!(looks_like_handle("union:on_57d81faa093cd4bd"));
        assert!(looks_like_handle("tenant:1:uid:7308551234"));
        assert!(looks_like_handle("app:cli_a5f8b3c2:open:ou_082e2586aa11"));
        assert!(!looks_like_handle("张伟"));
        assert!(!looks_like_handle("ou_bob")); // too short to be an id
        assert!(!looks_like_handle("Sarah Chen"));
        assert!(!looks_like_handle("alice@example.test"));
    }

    #[test]
    fn ext_ws_realm_parsing() {
        assert_eq!(ext_ws_realm("lark-1:id:730855"), Some("lark-1"));
        assert_eq!(ext_ws_realm("lark-conn-1:stable:abc"), Some("lark-conn-1"));
        assert_eq!(ext_ws_realm("acme.prod:id:u_7"), Some("acme.prod"));
        assert_eq!(ext_ws_realm("on_57d81faa093cd4bd"), None);
        assert_eq!(ext_ws_realm("lark-1:other:730855"), None);
        assert_eq!(ext_ws_realm("BAD:id:730855"), None);
        assert_eq!(ext_ws_realm("lark-1:id:"), None);
    }

    #[test]
    fn opaque_handle_by_family() {
        assert!(is_opaque_handle("ext_ws", "lark-1:id:730855"));
        assert!(is_opaque_handle("feishu_user", "on_57d81faa093cd4bd"));
        assert!(is_opaque_handle("feishu_app", "cli_b81"));
        assert!(is_opaque_handle("slack_user", "U0123ABCD"));
        assert!(!is_opaque_handle("email", "alice@example.test"));
        assert!(!is_opaque_handle("phone", "+8613800138000"));
        assert!(!is_opaque_handle("github_user", "linyuan"));
        assert!(!is_opaque_handle("card", "•••• 4821"));
    }
}
