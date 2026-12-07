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
//! change log tells it from your own edits. [`tenant_org_in_system`] maps a provider's organization
//! key (`tenant_key`) to an organization party.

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

/// Built-in adapter tenant system id used only by the pre-v2 [`tenant_org`] helper;
/// `channel.v2` plugins always call [`tenant_org_in_system`] with [`CHANNEL_TENANT_SYSTEM`] and
/// plugin-reported provenance labels.
const LEGACY_FEISHU_TENANT_SYSTEM: &str = "feishu_tenant";
/// The platform-agnostic accounts system for `channel.v2` enterprise organization tenants.
pub const CHANNEL_TENANT_SYSTEM: &str = "channel_tenant";
/// The name of an external organization nothing names yet, before the space it was seen in.
pub const EXTERNAL_ORG: &str = "外部组织";
/// Default provenance label for directory-synced email accounts when no plugin label is supplied.
const DEFAULT_DIRECTORY_SOURCE_LABEL: &str = "目录同步";
/// Maximum byte length of a validated opaque avatar asset ID (mirrors `MAX_OPAQUE_ID_BYTES`).
const MAX_AVATAR_ASSET_ID_BYTES: usize = 256;
/// Reserved Hub-internal ID prefix refused on remote identifiers.
const HUB_INTERNAL_ID_PREFIX: &str = "fp:";

/// Validated opaque `channel.v2` avatar asset reference served exclusively through the same-origin
/// Hub proxy `/api/parties/{id}/avatar` (never a raw external third-party URL).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvatarAsset {
    pub asset_id: String,
    pub connection_id: String,
    pub space_id: Option<String>,
}

fn is_valid_avatar_asset_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_AVATAR_ASSET_ID_BYTES
        && !value.starts_with(HUB_INTERNAL_ID_PREFIX)
        && value != "."
        && value != ".."
        && value.bytes().all(|b| b >= 0x20 && b != 0x7f)
        && !value
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#' | '%'))
}

/// What a provider told about one account.
#[derive(Debug, Clone, Default)]
pub struct Enrichment {
    pub name: Option<String>,
    /// More handles of the same identity (e.g. a cross-app union id and a connection-scoped id).
    pub handles: Vec<ExtraHandle>,
    pub email: Option<String>,
    /// Legacy non-v2 HTTPS avatar URL. `channel.v2` (`ext_ws`) accounts MUST use [`Self::avatar_asset`]
    /// and leave this `None`.
    pub avatar_url: Option<String>,
    /// Validated `channel.v2` opaque avatar asset reference proxied via `/api/parties/{id}/avatar`.
    pub avatar_asset: Option<AvatarAsset>,
    /// The organization party the person belongs to ([`tenant_org_in_system`]).
    pub org_id: Option<String>,
    /// Department path at that organization (“基础架构 / 存储 / NoSQL”).
    pub dept: Option<String>,
    /// Job title at that organization.
    pub title: Option<String>,
    /// Found in the own organization's directory (`source = sync`); otherwise the name came from a
    /// chat (`source = chat`).
    pub directory: bool,
    /// Optional provenance label reported by the plugin/connector for newly added email accounts
    /// (defaults to generic directory sync when omitted).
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
    /// The party's stored avatar was updated.
    pub avatar_updated: bool,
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
            // Never auto-merge into or out of owner "me": unconfirmed external evidence hitting
            // "me" MUST go through a human-approved `party_merge` proposal (`identify::propose_if_me`)
            // rather than silently escalating an external handle into owner privileges.
            if party.is_me() || op.is_me() {
                if mine_unconfirmed && !party.is_me() && op.is_me() {
                    let mut candidate_handles: Vec<&str> =
                        e.handles.iter().map(|h| h.handle.as_str()).collect();
                    if let Some(mail) = e.email.as_deref() {
                        candidate_handles.push(mail);
                    }
                    let proposed = super::identify::propose_if_me(
                        tx,
                        ws,
                        &op.id,
                        &party.id,
                        &acc.id,
                        &candidate_handles,
                    )?;
                    if proposed.is_none() {
                        let reason = steve_types::MergeProposalReason::ExternalHandleMatch {
                            name: op.name.clone(),
                        };
                        let _ = super::identify::propose_merge_into_me(
                            tx, ws, &party.id, &op.id, &acc.id, &reason,
                        )?;
                    }
                }
                continue;
            }
            // the unconfirmed one goes into the known one; two known people are for you to judge
            let (from, into) = if mine_unconfirmed {
                (party.id.clone(), op.id.clone())
            } else if theirs_unconfirmed {
                (op.id.clone(), party.id.clone())
            } else {
                continue;
            };
            if !viewer.sees(&op.visibility, &op.created_by) {
                continue;
            }
            crate::contacts::merge::merge_tx(tx, hooks, viewer, actor, &from, &into)?;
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
            revise(tx, party, &patch, before, after, actor)?;
            if out.promoted {
                let src = if e.directory { "sync" } else { "chat" };
                tx.contacts().set_source(&party.id, src)?;
            }
            if let Some(n) = &patch.name {
                super::identify::expire_ambiguous_name_proposals(tx, ws, &[n.as_str()])?;
            }
        }

        Ok(name)
    }

    fn avatar(&mut self, party: &Party, out: &mut Enriched) -> ApiResult<()> {
        let ws = self.ws;
        let tx = &mut *self.tx;
        let e = self.enrichment;
        // 3. avatar: `channel.v2` validated opaque `avatar_asset` is persisted with the same-origin
        // Hub proxy URL `/api/parties/{id}/avatar` (never a raw third-party URL).
        if let Some(asset) = e.avatar_asset.as_ref().filter(|a| {
            is_valid_avatar_asset_id(a.asset_id.trim()) && !a.connection_id.trim().is_empty()
        }) {
            let asset_id = asset.asset_id.trim();
            let connection_id = asset.connection_id.trim();
            let space_id = asset
                .space_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let proxy_url = format!("/api/parties/{}/avatar", party.id);
            let mut av = party.avatar.as_object().cloned().unwrap_or_default();
            let cur_asset = av.get("asset_id").and_then(Value::as_str);
            let cur_conn = av.get("connection_id").and_then(Value::as_str);
            let cur_url = av.get("url").and_then(Value::as_str);
            // Keep an active connection when the same `asset_id` arrives from multiple workspace
            // connections (e.g. dual bot + owner connection) to avoid ping-ponging `connection_id`.
            let keep_existing_conn = cur_asset == Some(asset_id)
                && cur_conn.filter(|c| !c.is_empty()).is_some_and(|c| {
                    c == connection_id
                        || steve_store::Connections(tx)
                            .get(c)
                            .ok()
                            .flatten()
                            .is_some_and(|rc| rc.workspace_id == ws && rc.status != "revoked")
                });
            let asset_changed = cur_asset != Some(asset_id);
            let needs_update = asset_changed
                || !keep_existing_conn
                || cur_url != Some(proxy_url.as_str())
                || (space_id.is_some() && av.get("space_id").and_then(Value::as_str) != space_id);
            if needs_update {
                av.insert("asset_id".into(), json!(asset_id));
                if !keep_existing_conn {
                    av.insert("connection_id".into(), json!(connection_id));
                }
                if let Some(sid) = space_id {
                    av.insert("space_id".into(), json!(sid));
                } else if asset_changed {
                    av.remove("space_id");
                }
                av.insert("url".into(), json!(proxy_url));
                tx.contacts().set_avatar(&party.id, &Value::Object(av))?;
                out.avatar_updated = true;
            }
            return Ok(());
        }
        // Defense-in-depth: `channel.v2` (`ext_ws`) accounts must never persist external
        // third-party `avatar_url` values into `parties.avatar["url"]`.
        if self.system.id == "ext_ws" {
            return Ok(());
        }
        // Non-v2 built-in adapters: keep https avatar when the person has none yet.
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
            out.avatar_updated = true;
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
                    viewer,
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
                            .unwrap_or_else(|| DEFAULT_DIRECTORY_SOURCE_LABEL.into()),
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
    if party.status != "active" || !matches!(party.kind.as_str(), "contact" | "bot") {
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
    if party.kind == "contact" {
        run.merge_owners(&mut party, &mut out)?;
        let name = run.name(&party, &mut out)?;
        run.avatar(&party, &mut out)?;
        run.job(&party, &mut out)?;
        run.email(&party, &name, &mut out)?;
    } else {
        run.avatar(&party, &mut out)?;
    }

    if out.renamed
        || out.promoted
        || out.org_linked
        || out.job_filled
        || out.email_added
        || out.merged_into.is_some()
        || out.account_named
        || out.avatar_updated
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
        "本公司组织租户"
    } else {
        "外部组织租户"
    };
    tenant_org_in_system(
        tx,
        ws,
        actor,
        LEGACY_FEISHU_TENANT_SYSTEM,
        "组织租户",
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
            // S6: If another enterprise tenant in this system is already bound to the workspace's
            // self-org, keep this distinct enterprise tenant on its own org party rather than
            // collapsing two companies into one org and mixing their domains/names.
            let self_org_taken_by_other_tenant = Accounts(tx)
                .of_party(ws, &o.id)?
                .iter()
                .any(|a| a.system_id == system.id && a.handle != key);
            if self_org_taken_by_other_tenant {
                new_external_tenant(tx, ws, actor, key, t, &name)?
            } else {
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
            }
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
            if !steve_store::Contacts::is_valid_domain(&d) {
                tracing::warn!(
                    ws,
                    org_id,
                    domain = %d,
                    "tenant_org: skipping malformed verified domain"
                );
                continue;
            }
            if merged.iter().any(|existing| existing == &d) {
                continue;
            }
            if let Some(owner) = tx.contacts().domain_owner(ws, &d)?
                && owner != org_id
            {
                tracing::warn!(
                    ws,
                    org_id,
                    existing_owner = %owner,
                    domain = %d,
                    "tenant_org: skipping verified domain already owned by another org"
                );
                continue;
            }
            merged.push(d);
            changed = true;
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

    #[test]
    fn enrich_never_auto_merges_unconfirmed_contact_into_me_and_opens_proposal() {
        use super::{CHANNEL_TENANT_SYSTEM, Enrichment, TenantHint, enrich, tenant_org_in_system};
        use crate::accounts::identify::{Hints, identify};
        use crate::accounts::service::{Record, ensure_seeds, own_system, record};
        use crate::accounts::{self, ports};
        use crate::contacts::merge::{merge_tx, merge_tx_confirmed};
        use crate::testkit::{ME, TestEnv, WS, caller};
        use steve_store::{Accounts, MergeProposals, Systems};

        let env = TestEnv::new(|_| {});
        let store = env.store();
        let p = ports();
        let viewer = steve_store::base::Viewer::bare(WS, ME);

        let (me_id, ext_acc_id, ext_party_id) = store
            .write(|tx| -> crate::ApiResult<(String, String, String)> {
                ensure_seeds(tx, WS)?;
                Systems(tx).upsert_declared(
                    "ext_ws",
                    "Channel",
                    "channel_v2",
                    steve_store::now(),
                )?;
                let me = crate::contacts::service::ensure_base(tx, &caller(WS, ME))?;
                let mail_sys = own_system(tx, WS, "mail")?;
                record(
                    tx,
                    &viewer,
                    ME,
                    &Record {
                        system_id: mail_sys.id,
                        party_id: me.id.clone(),
                        kind: "work_email".into(),
                        handle: "ada@example.test".into(),
                        display_name: me.name.clone(),
                        verified: true,
                        confidence: 1.0,
                        source: "manual".into(),
                        source_label: "手动".into(),
                    },
                )?;
                let identified = identify(
                    tx,
                    WS,
                    ME,
                    "ext_ws",
                    "tenant-a:id:peer_colleague",
                    &Hints {
                        display_name: Some("Peer Colleague".into()),
                        ..Hints::default()
                    },
                )?;
                Ok((me.id, identified.account_id, identified.party_id))
            })
            .unwrap();

        assert_ne!(ext_party_id, me_id);

        // Unconfirmed external contact reporting owner's email MUST NOT merge into "me".
        let res = store
            .write(|tx| {
                enrich(
                    tx,
                    &p.hooks,
                    WS,
                    ME,
                    &ext_acc_id,
                    &Enrichment {
                        name: Some("Peer Colleague".into()),
                        email: Some("ada@example.test".into()),
                        directory: true,
                        ..Enrichment::default()
                    },
                )
            })
            .unwrap();

        assert_eq!(res.merged_into, None, "must never auto-merge into owner me");
        assert_eq!(res.party_id, ext_party_id);

        store
            .read(|r| -> steve_store::Result<()> {
                let acc = Accounts(r).get(&ext_acc_id)?.unwrap();
                assert_eq!(
                    acc.party_id, ext_party_id,
                    "external handle must remain on its own party, not owner me"
                );
                let proposals = MergeProposals(r).pending(WS)?;
                assert!(
                    proposals
                        .iter()
                        .any(|mp| mp.from == ext_party_id && mp.into == me_id),
                    "collision with owner me must open a party_merge proposal"
                );
                Ok(())
            })
            .unwrap();

        // Defense-in-depth: unconfirmed `merge_tx` rejects `into.is_me()`, while confirmed path succeeds.
        let unconfirmed_err = store
            .write(|tx| merge_tx(tx, &p.hooks, &viewer, ME, &ext_party_id, &me_id))
            .expect_err("merge_tx must reject merging into me");
        assert!(
            unconfirmed_err.to_string().contains("确认")
                || unconfirmed_err.to_string().contains("confirmation")
        );

        let mg_id = store
            .write(|tx| merge_tx_confirmed(tx, &p.hooks, &viewer, ME, &ext_party_id, &me_id))
            .expect("merge_tx_confirmed allows explicit confirmed merge into me");
        assert!(mg_id.starts_with("mg_"));

        // Verify tenant_org_in_system B8 (org_domains conflict protection) and S6 (multi-enterprise isolation).
        let (org_a, org_b) = store
            .write(|tx| -> crate::ApiResult<(String, String)> {
                let a = tenant_org_in_system(
                    tx,
                    WS,
                    ME,
                    CHANNEL_TENANT_SYSTEM,
                    "Channel Org",
                    "Channel Org",
                    &TenantHint {
                        key: "tenant_a".into(),
                        own: true,
                        name: Some("Alpha Corp".into()),
                        seen_in: None,
                    },
                    &["alpha.example".into(), "bad domain!".into()],
                )?;
                let b = tenant_org_in_system(
                    tx,
                    WS,
                    ME,
                    CHANNEL_TENANT_SYSTEM,
                    "Channel Org",
                    "Channel Org",
                    &TenantHint {
                        key: "tenant_b".into(),
                        own: true,
                        name: Some("Beta Corp".into()),
                        seen_in: None,
                    },
                    &["alpha.example".into(), "beta.example".into()],
                )?;
                Ok((a, b))
            })
            .unwrap();

        assert_ne!(
            org_a, org_b,
            "second enterprise tenant must not collide onto self-org"
        );
        store
            .read(|r| -> steve_store::Result<()> {
                assert_eq!(r.contacts().domains(WS, &org_a)?, vec!["alpha.example"]);
                assert_eq!(r.contacts().domains(WS, &org_b)?, vec!["beta.example"]);
                Ok(())
            })
            .unwrap();

        // Direct `set_domains` conflict must NOT wipe org_b's existing domains.
        let conflict = store.write(|tx| -> steve_store::Result<()> {
            tx.contacts()
                .set_domains(WS, &org_b, &["beta.example".into(), "alpha.example".into()])
        });
        assert!(
            conflict.is_err(),
            "set_domains must reject cross-org domain conflict"
        );
        store
            .read(|r| -> steve_store::Result<()> {
                assert_eq!(
                    r.contacts().domains(WS, &org_b)?,
                    vec!["beta.example"],
                    "org_b's existing domains must remain intact after rejected conflict"
                );
                Ok(())
            })
            .unwrap();

        // B6: `ext_ws` enrichment persists validated avatar_asset proxy URL and ignores external URLs.
        let (v2_acc, v2_party) = store
            .write(|tx| -> crate::ApiResult<(String, String)> {
                let id = identify(
                    tx,
                    WS,
                    ME,
                    "ext_ws",
                    "tenant-a:id:u_avatar",
                    &Hints::default(),
                )?;
                Ok((id.account_id, id.party_id))
            })
            .unwrap();
        store
            .write(|tx| {
                enrich(
                    tx,
                    &p.hooks,
                    WS,
                    ME,
                    &v2_acc,
                    &Enrichment {
                        avatar_url: Some("https://evil.example/tracker.png".into()),
                        ..Enrichment::default()
                    },
                )
            })
            .unwrap();
        store
            .read(|r| -> steve_store::Result<()> {
                let party = r.contacts().party(&v2_party)?.unwrap();
                assert!(
                    party.avatar.get("url").is_none(),
                    "ext_ws must never persist raw external avatar_url"
                );
                Ok(())
            })
            .unwrap();

        store
            .write(|tx| {
                enrich(
                    tx,
                    &p.hooks,
                    WS,
                    ME,
                    &v2_acc,
                    &Enrichment {
                        avatar_asset: Some(accounts::AvatarAsset {
                            asset_id: "img_asset_1".into(),
                            connection_id: "con_v2_1".into(),
                            space_id: None,
                        }),
                        ..Enrichment::default()
                    },
                )
            })
            .unwrap();
        store
            .read(|r| -> steve_store::Result<()> {
                let party = r.contacts().party(&v2_party)?.unwrap();
                assert_eq!(
                    party.avatar.get("url").and_then(|v| v.as_str()),
                    Some(format!("/api/parties/{v2_party}/avatar").as_str())
                );
                assert_eq!(
                    party.avatar.get("asset_id").and_then(|v| v.as_str()),
                    Some("img_asset_1")
                );
                assert_eq!(
                    party.avatar.get("connection_id").and_then(|v| v.as_str()),
                    Some("con_v2_1")
                );
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn avatar_updates_emit_party_changed_support_bots_and_avoid_conn_ping_pong() {
        use super::{AvatarAsset, Enrichment, enrich};
        use crate::accounts::identify::{Hints, identify};
        use crate::accounts::ports;
        use crate::accounts::repo::NewAccount;
        use crate::accounts::service::{ensure_seeds, party_changed};
        use crate::contacts::repo::NewParty;
        use crate::contacts::stewards::new_bot_party;
        use crate::testkit::{ME, TestEnv, WS, caller};
        use serde_json::{Value, json};
        use steve_store::{Accounts, ConnRow, Connections, HealthState, Systems};
        use steve_types::BusEvent;

        let env = TestEnv::new(|_| {});
        let store = env.store();
        let p = ports();

        let (self_acc_a, self_acc_b, peer_acc, contact_bot_acc, legacy_bot_acc, legacy_bot_party) =
            store
                .write(|tx| -> crate::ApiResult<_> {
                    ensure_seeds(tx, WS)?;
                    Systems(tx).upsert_declared(
                        "ext_ws",
                        "Channel",
                        "channel_v2",
                        steve_store::now(),
                    )?;
                    let owner = crate::contacts::service::ensure_base(tx, &caller(WS, ME))?;
                    let mk_acc =
                        |party_id: &str, kind: &str, handle: &str, display_name: &str| NewAccount {
                            system_id: "ext_ws".into(),
                            family: "ext_ws".into(),
                            party_id: party_id.into(),
                            kind: kind.into(),
                            handle: handle.into(),
                            handle_display: handle.into(),
                            display_name: display_name.into(),
                            verified: true,
                            confidence: 1.0,
                            source: "test".into(),
                            source_label: "test".into(),
                        };
                    let a_self = Accounts(tx).insert(
                        WS,
                        &mk_acc(&owner.id, "personal", "tenant-a:id:self_a", "Owner"),
                    )?;
                    let b_self = Accounts(tx).insert(
                        WS,
                        &mk_acc(&owner.id, "personal", "tenant-a:id:self_b", "Owner B"),
                    )?;
                    let c_self = Accounts(tx).insert(
                        WS,
                        &mk_acc(&owner.id, "personal", "tenant-a:id:self_rev", "Owner Rev"),
                    )?;
                    let mut conns = Connections(tx);
                    for (cid, aid, status) in [
                        ("con_v2_a", a_self.id.as_str(), "ok"),
                        ("con_v2_b", b_self.id.as_str(), "ok"),
                        ("con_v2_rev", c_self.id.as_str(), "revoked"),
                    ] {
                        conns.insert(&ConnRow {
                            id: cid.into(),
                            workspace_id: WS.into(),
                            account_id: aid.into(),
                            adapter: "ext_ws".into(),
                            auth: "credential".into(),
                            granted_scopes: vec![],
                            caps: vec![],
                            disabled_caps: vec![],
                            credential_item: None,
                            status: status.into(),
                            health: HealthState::default(),
                            config: json!({}),
                            last_sync: Some(1),
                            created_by: ME.into(),
                            revision: 1,
                            created: 1,
                            updated: 1,
                        })?;
                    }
                    let peer = identify(
                        tx,
                        WS,
                        ME,
                        "ext_ws",
                        "tenant-a:id:u_peer",
                        &Hints {
                            display_name: Some("Alice".into()),
                            ..Hints::default()
                        },
                    )?;
                    let c_bot_party = new_bot_party(tx, WS, ME, "Bot One", "test")?;
                    let c_bot_acc = Accounts(tx).insert(
                        WS,
                        &mk_acc(&c_bot_party.id, "app_bot", "tenant-a:id:bot_1", "Bot One"),
                    )?;
                    let mut legacy_p = NewParty::new("bot", "Legacy Bot", ME);
                    legacy_p.source = "test".into();
                    let legacy_bot_party = tx.contacts().insert(WS, &legacy_p)?;
                    let l_bot_acc = Accounts(tx).insert(
                        WS,
                        &mk_acc(
                            &legacy_bot_party.id,
                            "app_bot",
                            "tenant-a:id:bot_legacy",
                            "Legacy Bot",
                        ),
                    )?;
                    Ok((
                        a_self.id,
                        b_self.id,
                        peer,
                        c_bot_acc.id,
                        l_bot_acc.id,
                        legacy_bot_party.id,
                    ))
                })
                .unwrap();

        let _ = (self_acc_a, self_acc_b);
        let _ = env.take_events();

        // 1. Pure avatar update sets `avatar_updated = true` and emits `party_changed`.
        let res1 = store
            .write(|tx| {
                enrich(
                    tx,
                    &p.hooks,
                    WS,
                    ME,
                    &peer_acc.account_id,
                    &Enrichment {
                        avatar_asset: Some(AvatarAsset {
                            asset_id: "a.u.71001.v1".into(),
                            connection_id: "con_v2_a".into(),
                            space_id: None,
                        }),
                        ..Enrichment::default()
                    },
                )
            })
            .unwrap();
        assert!(res1.avatar_updated);
        let events1 = env.take_events();
        assert!(events1.contains(&BusEvent::Domain(party_changed(WS, &peer_acc.party_id))));

        // 2. Identical repeat AND second active connection with same `asset_id` stay no-ops.
        let res_repeat = store
            .write(|tx| {
                enrich(
                    tx,
                    &p.hooks,
                    WS,
                    ME,
                    &peer_acc.account_id,
                    &Enrichment {
                        avatar_asset: Some(AvatarAsset {
                            asset_id: "a.u.71001.v1".into(),
                            connection_id: "con_v2_a".into(),
                            space_id: None,
                        }),
                        ..Enrichment::default()
                    },
                )
            })
            .unwrap();
        assert!(!res_repeat.avatar_updated);
        let res_other_active = store
            .write(|tx| {
                enrich(
                    tx,
                    &p.hooks,
                    WS,
                    ME,
                    &peer_acc.account_id,
                    &Enrichment {
                        avatar_asset: Some(AvatarAsset {
                            asset_id: "a.u.71001.v1".into(),
                            connection_id: "con_v2_b".into(),
                            space_id: None,
                        }),
                        ..Enrichment::default()
                    },
                )
            })
            .unwrap();
        assert!(!res_other_active.avatar_updated);
        assert!(env.take_events().is_empty());

        // 3. New `asset_id` switches both `asset_id` and `connection_id`, and clears stale
        //    `space_id` when the replacement asset omits `space_id` while keeping `space_id` for
        //    same-asset updates that omit `space_id`.
        let res_with_space = store
            .write(|tx| {
                enrich(
                    tx,
                    &p.hooks,
                    WS,
                    ME,
                    &peer_acc.account_id,
                    &Enrichment {
                        avatar_asset: Some(AvatarAsset {
                            asset_id: "a.u.71001.v1".into(),
                            connection_id: "con_v2_a".into(),
                            space_id: Some("sp_old_ctx".into()),
                        }),
                        ..Enrichment::default()
                    },
                )
            })
            .unwrap();
        assert!(res_with_space.avatar_updated);
        let res_same_asset_no_space = store
            .write(|tx| {
                enrich(
                    tx,
                    &p.hooks,
                    WS,
                    ME,
                    &peer_acc.account_id,
                    &Enrichment {
                        avatar_asset: Some(AvatarAsset {
                            asset_id: "a.u.71001.v1".into(),
                            connection_id: "con_v2_a".into(),
                            space_id: None,
                        }),
                        ..Enrichment::default()
                    },
                )
            })
            .unwrap();
        assert!(!res_same_asset_no_space.avatar_updated);
        store
            .read(|r| -> steve_store::Result<()> {
                let p_row = r.contacts().party(&peer_acc.party_id)?.unwrap();
                assert_eq!(
                    p_row.avatar.get("space_id").and_then(Value::as_str),
                    Some("sp_old_ctx")
                );
                Ok(())
            })
            .unwrap();
        let _ = env.take_events();

        let res2 = store
            .write(|tx| {
                enrich(
                    tx,
                    &p.hooks,
                    WS,
                    ME,
                    &peer_acc.account_id,
                    &Enrichment {
                        avatar_asset: Some(AvatarAsset {
                            asset_id: "a.u.71001.v2".into(),
                            connection_id: "con_v2_b".into(),
                            space_id: None,
                        }),
                        ..Enrichment::default()
                    },
                )
            })
            .unwrap();
        assert!(res2.avatar_updated);
        store
            .read(|r| -> steve_store::Result<()> {
                let p_row = r.contacts().party(&peer_acc.party_id)?.unwrap();
                assert!(
                    p_row.avatar.get("space_id").is_none(),
                    "switching to a new asset without space_id must drop stale space_id"
                );
                Ok(())
            })
            .unwrap();
        assert!(
            env.take_events()
                .contains(&BusEvent::Domain(party_changed(WS, &peer_acc.party_id)))
        );

        // 4. Switching away from a revoked stored `connection_id` succeeds even with same `asset_id`.
        let _ = store
            .write(|tx| {
                enrich(
                    tx,
                    &p.hooks,
                    WS,
                    ME,
                    &peer_acc.account_id,
                    &Enrichment {
                        avatar_asset: Some(AvatarAsset {
                            asset_id: "a.u.71001.v3".into(),
                            connection_id: "con_v2_rev".into(),
                            space_id: None,
                        }),
                        ..Enrichment::default()
                    },
                )
            })
            .unwrap();
        let _ = env.take_events();
        let res_rebind = store
            .write(|tx| {
                enrich(
                    tx,
                    &p.hooks,
                    WS,
                    ME,
                    &peer_acc.account_id,
                    &Enrichment {
                        avatar_asset: Some(AvatarAsset {
                            asset_id: "a.u.71001.v3".into(),
                            connection_id: "con_v2_a".into(),
                            space_id: None,
                        }),
                        ..Enrichment::default()
                    },
                )
            })
            .unwrap();
        assert!(res_rebind.avatar_updated);

        // 5. Bot parties (`contact` + `contact_kind = bot`, and legacy `kind = bot`) both receive avatars.
        let res_c_bot = store
            .write(|tx| {
                enrich(
                    tx,
                    &p.hooks,
                    WS,
                    ME,
                    &contact_bot_acc,
                    &Enrichment {
                        avatar_asset: Some(AvatarAsset {
                            asset_id: "a.u.bot1.v1".into(),
                            connection_id: "con_v2_a".into(),
                            space_id: None,
                        }),
                        ..Enrichment::default()
                    },
                )
            })
            .unwrap();
        assert!(res_c_bot.avatar_updated);
        let res_l_bot = store
            .write(|tx| {
                enrich(
                    tx,
                    &p.hooks,
                    WS,
                    ME,
                    &legacy_bot_acc,
                    &Enrichment {
                        avatar_asset: Some(AvatarAsset {
                            asset_id: "a.u.bot_legacy.v1".into(),
                            connection_id: "con_v2_a".into(),
                            space_id: None,
                        }),
                        ..Enrichment::default()
                    },
                )
            })
            .unwrap();
        assert!(res_l_bot.avatar_updated);
        let events_bots = env.take_events();
        assert!(events_bots.contains(&BusEvent::Domain(party_changed(WS, &legacy_bot_party))));

        store
            .read(|r| -> steve_store::Result<()> {
                let peer_p = r.contacts().party(&peer_acc.party_id)?.unwrap();
                assert_eq!(
                    peer_p.avatar.get("connection_id").and_then(Value::as_str),
                    Some("con_v2_a")
                );
                let l_bot_p = r.contacts().party(&legacy_bot_party)?.unwrap();
                assert_eq!(
                    l_bot_p.avatar.get("asset_id").and_then(Value::as_str),
                    Some("a.u.bot_legacy.v1")
                );
                assert_eq!(
                    l_bot_p.avatar.get("url").and_then(Value::as_str),
                    Some(format!("/api/parties/{legacy_bot_party}/avatar").as_str())
                );
                Ok(())
            })
            .unwrap();
    }
}
