//! Who is behind a handle. Called by channel messages, mail, calendar and
//! directory sync with whatever handle they saw; always ends with an account and a party:
//!
//! 1. an exact handle (`account_handles`, primary or extra) → its owner, following merges;
//! 2. an email whose local part matches one non-"me" owner's email under the same organization's
//!    domains (the `email_prefix` rule) → that owner (never auto-attaches to `"me"`);
//! 3. a display name matching the single workspace-wide active human contact's name or alias (across
//!    all visibility scopes, when visible, `real`, not `"me"`, and sharing an org by domain or
//!    signature) → a new unconfirmed contact plus a merge proposal, never a silent merge;
//! 4. otherwise a new unconfirmed contact, working at the domain's organization when there is one.

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::json;
use steve_store::base::links::{self, NewLink};
use steve_store::base::{DecisionKind, ObjRef, Viewer, Visibility};
use steve_store::{
    Accounts, ActiveHumanNameIndex, Connections, ContactMerges, Contacts, DecisionRows, MatchRules,
    MergeProposals, NameMatch, NewDecision, NewMergeProposal, Systems, W, normalize_human_name,
    uid,
};
use steve_types::{
    AvatarRef, DecisionPrompt, MergePartyCard, MergeProposalReason, PartyMergePrompt,
};

use super::repo::{Account, NewAccount, System};
use super::service::{self as svc, normalize, own_system};
use crate::contacts::repo::{NewParty, PARTY, Party};
use crate::contacts::service as contacts;
use crate::{ApiError, ApiResult};

/// Merge proposals from identification carry this confidence.
pub const PROPOSAL_CONFIDENCE: f64 = 0.6;
/// Accounts attached by the `email_prefix` rule.
pub const PREFIX_CONFIDENCE: f64 = 0.9;
/// Minimum normalized character length required before fuzzy name proposals are considered;
/// single-character names are far too ambiguous to link by name alone.
pub const MIN_FUZZY_NAME_CHARS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameProposalOutcome {
    Proposed,
    SuppressedAmbiguous,
    SuppressedTargetIsMe,
    HiddenOnPending,
    ExpiredOnNamesake,
}

impl NameProposalOutcome {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::SuppressedAmbiguous => "suppressed_ambiguous",
            Self::SuppressedTargetIsMe => "suppressed_target_is_me",
            Self::HiddenOnPending => "hidden_on_pending",
            Self::ExpiredOnNamesake => "expired_on_namesake",
        }
    }
}

fn record_name_outcome(outcome: NameProposalOutcome) {
    metrics::counter!(
        "steve_accounts_name_proposal_total",
        "outcome" => outcome.as_str()
    )
    .increment(1);
}

pub(crate) fn record_name_proposal_hidden_on_pending() {
    record_name_outcome(NameProposalOutcome::HiddenOnPending);
}

/// What the caller saw besides the handle.
#[derive(Debug, Clone, Default)]
pub struct Hints {
    /// The sender's display name (mail `From` name, chat nickname).
    pub display_name: Option<String>,
    /// The organization a mail signature names (“Sarah Chen · Acme” → `Acme`).
    pub signature_org: Option<String>,
    /// More handles of the same identity, each valid only under a connection (Feishu `open_id` per app).
    pub extra: Vec<ExtraHandle>,
    /// `source` of a new account (default `identify`) and its label (“邮件 · 10-29”, “Acme 客户群”).
    pub source: Option<String>,
    pub source_label: Option<String>,
    /// Account kind of a new account; default `work_email` for an email under a known organization,
    /// else `personal`. `bot` / `app_bot` (another bot seen in a chat) make a new identity a bot party
    /// (`contact_kind = bot`) with no 负责人 yet, never a merge proposal.
    pub kind: Option<String>,
    /// Visibility of a new contact (default `workspace`).
    pub visibility: Option<Visibility>,
}

/// A handle that is only valid under one connection (Feishu `open_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraHandle {
    pub handle: String,
    pub connection_id: Option<String>,
}

/// The result of [`identify`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Identified {
    pub account_id: String,
    /// The current owner (after merges).
    pub party_id: String,
    /// The own organization's account (an app bot of ours): not a contact to talk to.
    pub is_ours: bool,
    /// A new account was created.
    pub created: bool,
    /// The merge proposal opened (step 3), if any.
    pub proposal: Option<String>,
}

fn exact_account(
    w: &mut W<'_>,
    ws: &str,
    system: &System,
    h: &svc::Handle,
    hints: &Hints,
) -> ApiResult<Option<Identified>> {
    // 1. exact handle: the primary, then the extra ones
    let mut hit = Accounts(w).by_handle(ws, &system.family, &h.handle)?;
    for x in &hints.extra {
        if hit.is_some() {
            break;
        }
        hit = Accounts(w).by_handle(ws, &system.family, x.handle.trim())?;
    }
    if let Some(account_id) = hit {
        let a = Accounts(w)
            .get(&account_id)?
            .ok_or_else(|| ApiError::not_found("账号"))?;
        // remember the handles seen with it, so a message carrying only one of them still matches
        Accounts(w).add_handle(ws, &system.family, &h.handle, &a.id, None)?;
        add_extra(w, ws, system, &a.id, hints)?;
        let p = w
            .contacts()
            .current_party(&a.party_id)?
            .ok_or_else(|| ApiError::not_found("联系人"))?;
        return Ok(Some(Identified {
            account_id: a.id,
            is_ours: is_ours(w, &p)?,
            party_id: p.id,
            created: false,
            proposal: None,
        }));
    }
    Ok(None)
}

fn is_ours(w: &mut W<'_>, party: &Party) -> ApiResult<bool> {
    if party.is_self_org() {
        return Ok(true);
    }
    if party.contact_kind.as_deref() != Some("bot") {
        return Ok(false);
    }
    for account in Accounts(w).of_party(&party.workspace_id, &party.id)? {
        if Connections(w)
            .brief(&account.id)?
            .is_some_and(|connection| connection.status != "revoked")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn identified_kind(system: &System, org: Option<&str>, hints: &Hints) -> String {
    hints.kind.clone().unwrap_or_else(|| {
        if system.family == "email" && org.is_some() {
            "work_email".into()
        } else {
            "personal".into()
        }
    })
}

struct AccountTemplate<'a> {
    system: &'a System,
    handle: &'a svc::Handle,
    kind: &'a str,
    display_name: &'a str,
}

impl AccountTemplate<'_> {
    fn for_party(
        &self,
        party: &str,
        verified: bool,
        confidence: f64,
        source: &str,
        label: &str,
    ) -> NewAccount {
        NewAccount {
            system_id: self.system.id.clone(),
            family: self.system.family.clone(),
            party_id: party.into(),
            kind: self.kind.into(),
            handle: self.handle.handle.clone(),
            handle_display: self.handle.display.clone(),
            display_name: self.display_name.into(),
            verified,
            confidence,
            source: source.into(),
            source_label: label.into(),
        }
    }
}

/// Identifies `handle` of `system_id` in `ws` inside the caller's transaction. `actor` is the user on
/// whose behalf it runs (the connection's owner): new contacts are created by them, and only contacts
/// they can see are proposed as a match.
pub fn identify(
    w: &mut W<'_>,
    ws: &str,
    actor: &str,
    system_id: &str,
    handle: &str,
    hints: &Hints,
) -> ApiResult<Identified> {
    svc::ensure_seeds(w, ws)?;
    let system = own_system(w, ws, system_id)?;
    let h = normalize(&system, handle).ok_or_else(|| ApiError::invalid("handle"))?;

    if let Some(known) = exact_account(w, ws, &system, &h, hints)? {
        return Ok(known);
    }

    let org = match (system.family.as_str(), h.handle.split_once('@')) {
        ("email", Some((_, domain))) => w.contacts().domain_owner(ws, domain)?,
        _ => None,
    };
    let kind = identified_kind(&system, org.as_deref(), hints);
    let source = hints.source.clone().unwrap_or_else(|| "identify".into());
    let label = hints
        .source_label
        .clone()
        .unwrap_or_else(|| svc::default_label(&source).into());
    let display_name = hints
        .display_name
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let new_account = AccountTemplate {
        system: &system,
        handle: &h,
        kind: &kind,
        display_name: &display_name,
    };

    // 2. the email prefix rule
    if system.family == "email"
        && let Some(owner) = by_prefix(w, ws, &h.handle, org.as_deref())?
    {
        let a = Accounts(w).insert(
            ws,
            &new_account.for_party(
                &owner.id,
                true,
                PREFIX_CONFIDENCE,
                "rule:email_prefix",
                svc::default_label("rule:email_prefix"),
            ),
        )?;
        created(w, ws, actor, &a, &system, hints)?;
        return Ok(Identified {
            account_id: a.id,
            is_ours: is_ours(w, &owner)?,
            party_id: owner.id,
            created: true,
            proposal: None,
        });
    }

    let name = if display_name.is_empty() {
        h.display.clone()
    } else {
        display_name.clone()
    };
    // a bot is not a person: its own bot party, nobody's yet
    if matches!(kind.as_str(), "bot" | "app_bot") {
        let bot = crate::contacts::stewards::new_bot_party(w, ws, actor, &name, "identify")?;
        let a = Accounts(w).insert(
            ws,
            &new_account.for_party(&bot.id, true, 1.0, &source, &label),
        )?;
        created(w, ws, actor, &a, &system, hints)?;
        return Ok(Identified {
            account_id: a.id,
            party_id: bot.id,
            is_ours: false,
            created: true,
            proposal: None,
        });
    }

    // 3. a fuzzy clue: workspace-wide unique human name + same organization → proposal;
    //    2+ active human namesakes (including the target contact's primary name) → suppress proposal;
    // 4. else unconfirmed contact.
    let viewer = Viewer::bare(ws, actor);
    let mut clue = same_name(w, &viewer, &display_name, org.as_deref(), hints)?;
    let contact = new_contact(w, ws, actor, &name, org.as_deref(), hints)?;
    if let Some((into, reason)) = clue.as_ref()
        && is_name_proposal_ambiguous(w, ws, &contact.id, &into.id, reason)?
    {
        record_name_outcome(NameProposalOutcome::SuppressedAmbiguous);
        clue = None;
    }
    let (verified, confidence) = if clue.is_some() {
        (false, PROPOSAL_CONFIDENCE)
    } else {
        (true, 1.0)
    };
    let a = Accounts(w).insert(
        ws,
        &new_account.for_party(&contact.id, verified, confidence, &source, &label),
    )?;
    created(w, ws, actor, &a, &system, hints)?;
    let proposal = match clue {
        Some((into, reason)) => {
            let prop = propose(w, ws, &contact, &into, &a, &reason)?;
            if prop.is_some() {
                record_name_outcome(NameProposalOutcome::Proposed);
            }
            prop
        }
        None => None,
    };
    Ok(Identified {
        account_id: a.id,
        party_id: contact.id,
        is_ours: false,
        created: true,
        proposal,
    })
}

/// One more handle of an identity, in any system: what an adapter knows of a sender besides its
/// primary handle (an email next to an internal user id), with its handles valid only under one
/// connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnyHandle {
    /// A `systems.id`.
    pub system: String,
    pub handle: String,
    pub extra: Vec<ExtraHandle>,
}

/// The account holding `handle` of `system` or one of `extra` (normalized), if any.
fn held(
    w: &mut W<'_>,
    ws: &str,
    system: &System,
    handle: &str,
    extra: &[ExtraHandle],
) -> ApiResult<Option<String>> {
    if let Some(h) = normalize(system, handle)
        && let Some(a) = Accounts(w).by_handle(ws, &system.family, &h.handle)?
    {
        return Ok(Some(a));
    }
    for x in extra {
        let x = x.handle.trim();
        if !x.is_empty()
            && let Some(a) = Accounts(w).by_handle(ws, &system.family, x)?
        {
            return Ok(Some(a));
        }
    }
    Ok(None)
}

/// What a handle attached to a known party gets.
pub(crate) struct Attach<'a> {
    pub kind: &'a str,
    pub display_name: &'a str,
    pub source: &'a str,
    pub source_label: &'a str,
}

/// Attaches `handle` of `system_id` (and its `extra` handles) to `party` as a new account, when
/// nobody holds it yet. A handle held already only gets the extra handles, and only when its
/// account is that party's. Unknown systems and handles that do not normalize are skipped (`None`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn attach_handle(
    w: &mut W<'_>,
    ws: &str,
    actor: &str,
    party: &str,
    system_id: &str,
    handle: &str,
    extra: &[ExtraHandle],
    what: &Attach<'_>,
) -> ApiResult<Option<String>> {
    let Some(system) = Systems(w).get(ws, system_id)? else {
        return Ok(None);
    };
    let Some(h) = normalize(&system, handle) else {
        return Ok(None);
    };
    let hints = Hints {
        extra: extra.to_vec(),
        ..Hints::default()
    };
    if let Some(id) = held(w, ws, &system, handle, extra)? {
        let a = Accounts(w)
            .get(&id)?
            .ok_or_else(|| ApiError::not_found("账号"))?;
        if w.contacts()
            .current_party(&a.party_id)?
            .is_some_and(|p| p.id == party)
        {
            Accounts(w).add_handle(ws, &system.family, &h.handle, &a.id, None)?;
            add_extra(w, ws, &system, &a.id, &hints)?;
        }
        return Ok(Some(id));
    }
    let a = Accounts(w).insert(
        ws,
        &NewAccount {
            system_id: system.id.clone(),
            family: system.family.clone(),
            party_id: party.into(),
            kind: what.kind.into(),
            handle: h.handle,
            handle_display: h.display,
            display_name: what.display_name.trim().into(),
            verified: true,
            confidence: 1.0,
            source: what.source.into(),
            source_label: what.source_label.into(),
        },
    )?;
    created(w, ws, actor, &a, &system, &hints)?;
    Ok(Some(a.id))
}

/// [`identify`] for an identity known by several handles, in any systems: `handle` of `system_id`
/// (with `hints.extra`) and `aliases`. The party already holding one of them (the primary first,
/// then each alias in order) is the one: the primary is attached to it when it is new there, and so
/// is every alias nobody holds yet. With no hit, [`identify`] of the primary decides (a match by
/// rule, a proposal, a new unconfirmed contact) and the aliases are attached to what it found.
/// Without aliases this is [`identify`].
pub fn identify_any(
    w: &mut W<'_>,
    ws: &str,
    actor: &str,
    system_id: &str,
    handle: &str,
    aliases: &[AnyHandle],
    hints: &Hints,
) -> ApiResult<Identified> {
    if aliases.is_empty() {
        return identify(w, ws, actor, system_id, handle, hints);
    }
    svc::ensure_seeds(w, ws)?;
    let system = own_system(w, ws, system_id)?;
    normalize(&system, handle).ok_or_else(|| ApiError::invalid("handle"))?;
    let source = hints.source.clone().unwrap_or_else(|| "identify".into());
    let label = hints
        .source_label
        .clone()
        .unwrap_or_else(|| svc::default_label(&source).into());
    let kind = hints.kind.clone().unwrap_or_else(|| "personal".into());
    let display_name = hints.display_name.clone().unwrap_or_default();
    let what = Attach {
        kind: &kind,
        display_name: &display_name,
        source: &source,
        source_label: &label,
    };
    if held(w, ws, &system, handle, &hints.extra)?.is_none() {
        let mut found = None;
        for a in aliases {
            let Some(sys) = Systems(w).get(ws, &a.system)? else {
                continue;
            };
            let Some(id) = held(w, ws, &sys, &a.handle, &a.extra)? else {
                continue;
            };
            let Some(acc) = Accounts(w).get(&id)? else {
                continue;
            };
            if let Some(p) = w
                .contacts()
                .current_party(&acc.party_id)?
                .filter(|p| p.status == "active")
            {
                found = Some(p.id);
                break;
            }
        }
        if let Some(p) = found {
            attach_handle(w, ws, actor, &p, system_id, handle, &hints.extra, &what)?;
        }
    }
    let id = identify(w, ws, actor, system_id, handle, hints)?;
    for a in aliases {
        attach_handle(
            w,
            ws,
            actor,
            &id.party_id,
            &a.system,
            &a.handle,
            &a.extra,
            &what,
        )?;
    }
    Ok(id)
}

fn add_extra(
    w: &mut W<'_>,
    ws: &str,
    system: &System,
    account: &str,
    hints: &Hints,
) -> ApiResult<()> {
    for x in &hints.extra {
        let handle = x.handle.trim();
        if !handle.is_empty() {
            Accounts(w).add_handle(
                ws,
                &system.family,
                handle,
                account,
                x.connection_id.as_deref(),
            )?;
        }
    }
    Ok(())
}

/// The bookkeeping after a new account: extra handles, audit, events.
fn created(
    w: &mut W<'_>,
    ws: &str,
    actor: &str,
    a: &Account,
    system: &System,
    hints: &Hints,
) -> ApiResult<()> {
    add_extra(w, ws, system, &a.id, hints)?;
    w.audit(
        ws,
        actor,
        "account.create",
        &a.id,
        &json!({ "system": a.system_id, "party": a.party_id, "source": a.source }),
    )?;
    w.emit(svc::account_event(ws, &a.id));
    w.emit(svc::party_changed(ws, &a.party_id));
    Ok(())
}

/// Step 2: the one non-`"me"` owner of an email with the same local part, if the rule allows it.
/// `"me"` is still collected into `owners` so an overlap suppresses attaching to anyone else, and
/// when `"me"` is the sole owner the rule returns `None` (`"me"` only links via verified unique IDs).
fn by_prefix(w: &mut W<'_>, ws: &str, email: &str, org: Option<&str>) -> ApiResult<Option<Party>> {
    let Some(rule) = MatchRules(w).prefix(ws)?.filter(|r| r.enabled) else {
        return Ok(None);
    };
    let Some((local, _)) = email.split_once('@') else {
        return Ok(None);
    };
    let cfg = &rule.config;
    if cfg.exclude.iter().any(|x| x.eq_ignore_ascii_case(local))
        || (local.chars().count() as i64) < cfg.min_len
        || (cfg.same_org_only && org.is_none())
    {
        return Ok(None);
    }
    let mut owners: Vec<Party> = Vec::new();
    for (handle, account) in Accounts(w).emails_with_local(ws, local)? {
        if cfg.same_org_only {
            let domain = handle.split_once('@').map(|(_, d)| d).unwrap_or("");
            if w.contacts().domain_owner(ws, domain)?.as_deref() != org {
                continue;
            }
        }
        let Some(a) = Accounts(w).get(&account)? else {
            continue;
        };
        if let Some(p) = w
            .contacts()
            .current_party(&a.party_id)?
            .filter(|p| p.status == "active")
            && !owners.iter().any(|o| o.id == p.id)
        {
            owners.push(p);
        }
    }
    Ok(match owners.as_slice() {
        [only] if !only.is_me() && !only.rels.iter().any(|r| r == "me") => Some(only.clone()),
        _ => None,
    })
}

pub(crate) fn record_name_proposal_expired() {
    record_name_outcome(NameProposalOutcome::ExpiredOnNamesake);
}

fn is_me_party(p: &Party) -> bool {
    p.is_me() || p.rels.iter().any(|r| r == "me")
}

/// Step 3: the unique active human contact across the workspace whose trimmed name or alias matches
/// `display_name` (case-insensitive Unicode, ≥2 characters), provided it is visible, confirmed
/// (`real`), not `"me"`, and works at `org` or `signature_org`. Two or more matching human contacts
/// (including unconfirmed contacts or `"me"`) suppress all fuzzy name proposals.
fn same_name(
    w: &mut W<'_>,
    viewer: &Viewer,
    display_name: &str,
    org: Option<&str>,
    hints: &Hints,
) -> ApiResult<Option<(Party, MergeProposalReason)>> {
    let trimmed = display_name.trim();
    if normalize_human_name(trimmed).chars().count() < MIN_FUZZY_NAME_CHARS {
        return Ok(None);
    }
    let p = match Contacts::new(w).match_active_human_name(&viewer.ws, trimmed, &[])? {
        NameMatch::Many => {
            record_name_outcome(NameProposalOutcome::SuppressedAmbiguous);
            return Ok(None);
        }
        NameMatch::None => return Ok(None),
        NameMatch::One(p) => *p,
    };
    if is_me_party(&p) {
        record_name_outcome(NameProposalOutcome::SuppressedTargetIsMe);
        return Ok(None);
    }
    if p.contact_kind.as_deref() != Some("real") || !viewer.sees(&p.visibility, &p.created_by) {
        return Ok(None);
    }
    let sig = hints
        .signature_org
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut why = None;
    for j in contacts::jobs_in(w, viewer, &p.id)?
        .into_iter()
        .filter(|j| j.to.is_none())
    {
        if org == Some(j.org_id.as_str()) {
            why = Some(MergeProposalReason::SameNameSameOrg {
                display_name: trimmed.to_owned(),
                org_name: j.org_name,
                contact_name: p.name.clone(),
            });
            break;
        }
        if let Some(s) = sig {
            let aliases = w
                .contacts()
                .party(&j.org_id)?
                .map(|o| o.aliases)
                .unwrap_or_default();
            if j.org_name.to_lowercase() == s.to_lowercase()
                || aliases.iter().any(|a| a.to_lowercase() == s.to_lowercase())
            {
                why = Some(MergeProposalReason::SignatureSameOrg {
                    display_name: trimmed.to_owned(),
                    signature_org: s.to_owned(),
                    contact_name: p.name.clone(),
                });
                break;
            }
        }
    }
    Ok(why.map(|reason| (p, reason)))
}

fn proposal_name_keys(reason: &MergeProposalReason) -> BTreeSet<String> {
    let names: [&str; 2] = match reason {
        MergeProposalReason::SameNameSameOrg {
            display_name,
            contact_name,
            ..
        }
        | MergeProposalReason::SignatureSameOrg {
            display_name,
            contact_name,
            ..
        } => [display_name.as_str(), contact_name.as_str()],
        MergeProposalReason::VerifiedSelfHandle { .. }
        | MergeProposalReason::ExternalHandleMatch { .. }
        | MergeProposalReason::MeEmail { .. } => return BTreeSet::new(),
    };
    let mut keys = BTreeSet::new();
    for raw in names {
        let key = normalize_human_name(raw);
        if key.chars().count() >= MIN_FUZZY_NAME_CHARS {
            keys.insert(key);
        }
    }
    keys
}

/// Whether a name-based proposal (`SameNameSameOrg` / `SignatureSameOrg`) has become ambiguous
/// because at least one active human contact other than `(from_id, into_id)` now matches its
/// normalized display name or target contact name. Unique-ID proposals always return `false`.
pub(crate) fn is_name_proposal_ambiguous(
    r: &mut impl steve_store::Read,
    ws: &str,
    from_id: &str,
    into_id: &str,
    reason: &MergeProposalReason,
) -> ApiResult<bool> {
    let keys = proposal_name_keys(reason);
    if keys.is_empty() {
        return Ok(false);
    }
    let exclude = [from_id, into_id];
    for key in keys {
        if !matches!(
            Contacts::new(r).match_active_human_name(ws, &key, &exclude)?,
            NameMatch::None
        ) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Same ambiguity rule evaluated against a preloaded per-request [`ActiveHumanNameIndex`].
pub(crate) fn is_name_proposal_ambiguous_in_index(
    index: &ActiveHumanNameIndex,
    from_id: &str,
    into_id: &str,
    reason: &MergeProposalReason,
) -> bool {
    let exclude = [from_id, into_id];
    proposal_name_keys(reason)
        .iter()
        .any(|key| index.has_match_excluding(key, &exclude))
}

/// A new `unconfirmed` contact, with a `works_at` link when the organization is known.
fn new_contact(
    w: &mut W<'_>,
    ws: &str,
    actor: &str,
    name: &str,
    org: Option<&str>,
    hints: &Hints,
) -> ApiResult<Party> {
    let name: String = name.chars().take(80).collect();
    let mut p = NewParty::new("contact", &name, actor);
    p.contact_kind = Some("unconfirmed".into());
    p.source = "identify".into();
    p.visibility = hints.visibility.clone().unwrap_or(Visibility::Workspace);
    let p = w.contacts().insert(ws, &p)?;
    if let Some(o) = org {
        let mut l = NewLink::new(
            ObjRef::new(PARTY, &p.id),
            "works_at",
            ObjRef::new(PARTY, o),
            "infer",
        );
        l.props = json!({ "title": null, "dept": null, "from": null, "to": null });
        links::Links(w).add(ws, &l)?;
    }
    w.audit(
        ws,
        actor,
        "party.create",
        &p.id,
        &json!({ "type": "contact", "unconfirmed": true }),
    )?;
    w.emit(svc::party_changed(ws, &p.id));
    Ok(p)
}

/// A contact seen for the first time that carries one of your verified email addresses (`me`):
/// opens a `party_merge` approval proposal of `party` into `me` (never merges silently, and never
/// matches by name or email domain). Merging an unconfirmed inbound contact into `"我"` without a
/// proven OAuth self-claim (`reclaim_self_keys`) or human approval would escalate an external handle
/// into owner identity. Only an unconfirmed, active contact into a verified `"me"` party is
/// proposed; a pair rejected before is not proposed again. Returns the proposal id.
pub fn propose_if_me(
    w: &mut W<'_>,
    ws: &str,
    me: &str,
    party: &str,
    account: &str,
    handles: &[&str],
) -> ApiResult<Option<String>> {
    let (Some(me), Some(from)) = (w.contacts().party(me)?, w.contacts().current_party(party)?)
    else {
        return Ok(None);
    };
    if !me.is_me()
        || !w.contacts().is_verified_me_party(ws, &me)?
        || from.id == me.id
        || from.status != "active"
        || from.contact_kind.as_deref() != Some("unconfirmed")
    {
        return Ok(None);
    }
    let Some(a) = Accounts(w).get(account)? else {
        return Ok(None);
    };
    let emails: Vec<String> = handles
        .iter()
        .map(|h| h.trim().to_lowercase())
        .filter(|h| {
            h.split_once('@')
                .is_some_and(|(l, d)| !l.is_empty() && d.contains('.'))
        })
        .collect();
    if emails.is_empty() {
        return Ok(None);
    }
    let user_email = steve_store::UserRows(w)
        .email(me.user_id.as_deref().unwrap_or_default())?
        .map(|email| email.trim().to_lowercase());
    let owners = w.contacts().merged_party_ids(&me.id)?;
    let me_emails: Vec<String> = Accounts(w)
        .primary_emails(ws, &owners)?
        .into_iter()
        .map(|e| e.trim().to_lowercase())
        .collect();
    let aliases: Vec<String> = me.aliases.iter().map(|x| x.trim().to_lowercase()).collect();
    let reason = emails
        .iter()
        .find(|e| aliases.contains(e) || user_email.as_ref() == Some(*e) || me_emails.contains(e))
        .map(|e| MergeProposalReason::MeEmail {
            email: e.clone(),
            me_name: me.name.clone(),
        });
    match reason {
        Some(r) => propose(w, ws, &from, &me, &a, &r),
        None => Ok(None),
    }
}

/// Opens a `party_merge` approval proposal when an active non-bot/non-me contact (either
/// `unconfirmed` or manually edited `real`) collides with a verified owner `"me"` via a verified or
/// external account handle without automatic merging.
pub fn propose_merge_into_me(
    w: &mut W<'_>,
    ws: &str,
    from_id: &str,
    me_id: &str,
    account: &str,
    reason: &MergeProposalReason,
) -> ApiResult<Option<String>> {
    let (Some(from), Some(me)) = (
        w.contacts().current_party(from_id)?,
        w.contacts().current_party(me_id)?,
    ) else {
        return Ok(None);
    };
    if !me.is_me()
        || !w.contacts().is_verified_me_party(ws, &me)?
        || from.id == me.id
        || from.is_me()
        || from.kind != "contact"
        || from.status != "active"
        || !matches!(from.contact_kind.as_deref(), Some("unconfirmed" | "real"))
    {
        return Ok(None);
    }
    let Some(a) = Accounts(w).get(account)? else {
        return Ok(None);
    };
    propose(w, ws, &from, &me, &a, reason)
}

/// Builds distinguishing person details for one side of a merge proposal card.
pub(crate) fn build_merge_party_card(
    r: &mut impl steve_store::Read,
    viewer: &Viewer,
    party: &Party,
    preferred_account: Option<&Account>,
    platforms: &svc::PlatformResolver,
) -> ApiResult<MergePartyCard> {
    let jobs = contacts::jobs_in(r, viewer, &party.id)?;
    let job = jobs.iter().find(|j| j.to.is_none());

    let mut active_accounts: Vec<Account> = Accounts(r)
        .of_party(&viewer.ws, &party.id)?
        .into_iter()
        .filter(|a| a.status == "active")
        .collect();
    active_accounts.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));

    let preferred = preferred_account.filter(|a| a.status == "active");
    let email = preferred
        .filter(|a| a.family == "email")
        .map(|a| a.handle_display.clone())
        .or_else(|| {
            active_accounts
                .iter()
                .find(|a| a.family == "email" && a.verified)
                .map(|a| a.handle_display.clone())
        })
        .or_else(|| {
            active_accounts
                .iter()
                .find(|a| a.family == "email")
                .map(|a| a.handle_display.clone())
        });

    let primary = preferred
        .or_else(|| {
            active_accounts
                .iter()
                .find(|a| !crate::accounts::is_opaque_handle(&a.family, &a.handle_display))
        })
        .or_else(|| active_accounts.first());

    let (handle, system_name, handle_opaque) = match primary {
        Some(acc) => {
            let sys = platforms.resolve_system(r, acc)?;
            let opaque = crate::accounts::is_opaque_handle(&acc.family, &acc.handle_display);
            let display = if opaque {
                None
            } else {
                Some(acc.handle_display.clone())
            };
            (display, Some(sys.name), opaque)
        }
        None => (None, None, false),
    };

    let mut all_handles: Vec<(String, bool)> = Vec::new();
    for acc in &active_accounts {
        let opaque = crate::accounts::is_opaque_handle(&acc.family, &acc.handle_display);
        all_handles.push((acc.handle_display.clone(), opaque));
        all_handles.push((acc.handle.clone(), opaque));
        for (extra, _) in Accounts(r).handles_of(&acc.id)? {
            all_handles.push((extra, opaque));
        }
    }
    let trimmed_name = party.name.trim();
    let opaque_handles = all_handles
        .iter()
        .filter(|(_, opaque)| *opaque)
        .map(|(h, _)| h.as_str());
    let name = if crate::accounts::matches_raw_handle(trimmed_name, opaque_handles) {
        String::new()
    } else {
        trimmed_name.to_owned()
    };

    Ok(MergePartyCard {
        party_id: party.id.clone(),
        name,
        org: job.map(|j| j.org_name.clone()),
        dept: job.and_then(|j| j.dept.clone()),
        title: job.and_then(|j| j.title.clone()),
        email,
        handle,
        system_name,
        handle_opaque,
        avatar: serde_json::from_value::<AvatarRef>(party.avatar.clone()).unwrap_or_default(),
    })
}

/// Writes the merge proposal and opens its `party_merge` decision; the `party_merge` handler (P4)
/// acts on `merge` / `not_same` (and undo). `party_merge` falls outside the `DecisionTier::Decide`
/// whitelist, so it folds into passive review with zero blocking cards in "待我决定". A pair
/// rejected before is not proposed again.
fn propose(
    w: &mut W<'_>,
    ws: &str,
    from: &Party,
    into: &Party,
    a: &Account,
    reason: &MergeProposalReason,
) -> ApiResult<Option<String>> {
    if ContactMerges(w).was_split(ws, &from.id, &into.id)? {
        return Ok(None);
    }
    let mut proposals = MergeProposals(w);
    if proposals.rejected(ws, &from.id, &into.id)? {
        return Ok(None);
    }
    let id = uid("mp");
    if !proposals.insert(&NewMergeProposal {
        id: &id,
        workspace: ws,
        from: &from.id,
        into: &into.id,
        account: &a.id,
        reason,
        confidence: PROPOSAL_CONFIDENCE,
    })? {
        return Ok(None);
    }
    let platforms = svc::PlatformResolver::load(w, ws)?;
    let from_viewer = Viewer::bare(ws, &from.created_by);
    let into_viewer = Viewer::bare(ws, into.user_id.as_deref().unwrap_or(&into.created_by));
    let from_card = build_merge_party_card(w, &from_viewer, from, Some(a), &platforms)?;
    let into_card = build_merge_party_card(w, &into_viewer, into, None, &platforms)?;
    let card = steve_types::build_template_card(&steve_types::TemplateCardInput {
        title: format!(
            "把 {} 合进「{}」？",
            steve_types::clip_display_chars(&a.handle_display, 7),
            steve_types::clip_display_chars(&into.name, 7)
        ),
        impact: "同意后，两条账号记录会合并为同一位联系人（可随时再拆分）".into(),
        body: format!(
            "- **外部账号**：{}\n- **目标联系人**：{}",
            a.handle_display, into.name
        ),
        sources: vec![steve_types::CardSource {
            kind: steve_types::CardSourceKind::Account,
            label: "联系人档案".into(),
            href: Some(format!("#/people/{}", into.id)),
        }],
        options: vec![
            steve_types::CardOption {
                id: "merge".into(),
                label: "合并联系人".into(),
                effect: "把这两个身份合为同一位联系人".into(),
                recommended: true,
            },
            steve_types::CardOption {
                id: "not_same".into(),
                label: "不是同一人".into(),
                effect: "分开保留这两条联系人档案，不再重复提醒".into(),
                recommended: false,
            },
        ],
        terms: vec![],
        allow_free_text: false,
        fallback_used: false,
    });
    let d = DecisionRows(w).open(&NewDecision {
        workspace_id: ws.into(),
        kind: DecisionKind::Propose.code().into(),
        subject_type: "party_merge".into(),
        subject_id: id.clone(),
        item_id: None,
        session_id: None,
        question: String::new(),
        draft: None,
        options: Some(vec!["merge".into(), "not_same".into()]),
        requested_by: "steve".into(),
        question_template: Some(DecisionPrompt::PartyMerge(Box::new(PartyMergePrompt {
            handle: a.handle_display.clone(),
            into_name: into.name.clone(),
            reason: reason.clone(),
            from: from_card,
            into: into_card,
        }))),
        source: Some(steve_store::DecisionSource::Record),
        wait: None,
        card: Some(card),
    })?;
    MergeProposals(w).set_decision(&id, &d.id)?;
    Ok(Some(id))
}
