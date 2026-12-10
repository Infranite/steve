//! Domain rules of accounts: handle normalization, recording, editing and
//! removing accounts, the systems list and the match rules. The `*_tx` functions run inside a caller's
//! transaction, so the REST handlers, the conversational-config operations and identification share them.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, json};
use steve_store::base::Viewer;
use steve_store::{
    Accounts, ConnRow, Connections, Contacts, MatchRules, Read, Revisions, Systems, W,
};

use super::connections::Connections as ConnectionService;
use super::repo::{
    ACCOUNT, Account, AccountPatch, AccountQuery, ItemRef, MatchRule, NewAccount, System,
};
use crate::contacts::repo::Party;
use crate::contacts::service as contacts;
use crate::{ApiError, ApiResult, Caller, Check, Modules, own};

/// Account kinds.
pub const KINDS: [&str; 11] = [
    "personal",
    "work_email",
    "app_bot",
    "shared_mailbox",
    "bank_card",
    "service",
    "phone",
    "bot",
    "calendar",
    "root",
    "other",
];

/// `source_label` per `source` when the caller gives none (the prototype's wording).
pub fn default_label(source: &str) -> &'static str {
    match source {
        "me" => "你填的",
        "connect" => "你接入",
        "rule:email_prefix" => "邮箱前缀规则",
        "sync" => "通讯录同步",
        "chat" => "你说的",
        _ => "",
    }
}

pub(crate) fn account_event(ws: &str, id: &str) -> steve_types::DomainEvent {
    steve_types::PeopleEvent::Account {
        id: id.to_owned().into(),
        ws: ws.to_owned().into(),
    }
    .into()
}

/// Emitted only on explicit user/config mutations (never on background sync/enrich discovery)
/// so Connections/accounts settings pages stay quiet while member sync runs.
pub(crate) fn account_config_event(ws: &str, id: &str) -> steve_types::DomainEvent {
    steve_types::PeopleEvent::AccountConfig {
        id: id.to_owned().into(),
        ws: ws.to_owned().into(),
    }
    .into()
}

/// The party's page shows its accounts and counts them.
pub(crate) fn party_changed(ws: &str, id: &str) -> steve_types::DomainEvent {
    steve_types::PeopleEvent::Party {
        id: id.to_owned().into(),
        ws: ws.to_owned().into(),
    }
    .into()
}

// ---------------------------------------------------------------- handles

/// A handle after the system's `handle_rule`: what is stored and looked up, and what is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handle {
    pub handle: String,
    pub display: String,
}

/// Normalizes a raw handle for `system`. `email`: lower case, no white space, `local@domain`;
/// `phone`: digits and a leading `+`; `lower`; `none`: trimmed. Cards keep only the last four digits:
/// `card:<last4>:<system>`, shown as `•••• 4821`; the full number belongs in the vault. `None` when
/// nothing usable is left.
pub fn normalize(system: &System, raw: &str) -> Option<Handle> {
    if system.family == "card" {
        let digits: Vec<char> = raw.chars().filter(char::is_ascii_digit).collect();
        if digits.len() < 4 {
            return None;
        }
        let last4: String = digits[digits.len() - 4..].iter().collect();
        return Some(Handle {
            handle: format!("card:{last4}:{}", system.id),
            display: format!("•••• {last4}"),
        });
    }
    let h = match system.normalize() {
        "email" => {
            let h: String = raw
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
                .to_lowercase();
            let (local, domain) = h.split_once('@')?;
            if local.is_empty() || domain.is_empty() || domain.contains('@') {
                return None;
            }
            h
        }
        "phone" => {
            let t = raw.trim();
            let digits: String = t.chars().filter(char::is_ascii_digit).collect();
            if digits.is_empty() {
                return None;
            }
            if t.starts_with('+') {
                format!("+{digits}")
            } else {
                digits
            }
        }
        "lower" => raw.trim().to_lowercase(),
        _ => raw.trim().to_string(),
    };
    if h.is_empty() {
        return None;
    }
    let display = if system.normalize() == "email" || system.normalize() == "lower" {
        h.clone()
    } else {
        raw.trim().to_string()
    };
    Some(Handle { handle: h, display })
}

// ---------------------------------------------------------------- seeds, start

/// Seeds the built-in systems and the workspace's default match rule when missing.
pub fn ensure_seeds(w: &mut W<'_>, ws: &str) -> ApiResult<()> {
    let mut systems = Systems(w);
    if !systems.seeded()? {
        systems.seed()?;
    }
    let mut rules = MatchRules(w);
    if rules.prefix(ws)?.is_none() {
        rules.seed_prefix(ws)?;
    }
    Ok(())
}

/// Like contacts' `start`: “我” and the own organization exist, the seeds are there. Returns the
/// caller's viewer and “我”.
pub fn start(m: &Modules, who: &Caller) -> ApiResult<(Viewer, Party)> {
    let seeded = m.store.read::<_, steve_store::StoreError>(|r| {
        Ok(Systems(r).seeded()? && MatchRules(r).prefix(&who.ws)?.is_some())
    })?;
    if !seeded {
        m.store.write(|w| ensure_seeds(w, &who.ws))?;
    }
    contacts::start(m, who)
}

/// The system `id` of `ws`, or `404 没有这个系统`.
pub(crate) fn own_system(r: &mut impl Read, ws: &str, id: &str) -> ApiResult<System> {
    Systems(r)
        .get(ws, id)?
        .ok_or_else(|| ApiError::not_found("系统"))
}

/// The noun of a party type in `404 没有这个<noun>`.
fn noun(kind: &str) -> &'static str {
    match kind {
        "org" => "组织",
        "team" => "团队",
        _ => "联系人",
    }
}

/// An active contact, organization or team the viewer can see: an account's owner.
pub fn own_owner(r: &mut impl Read, viewer: &Viewer, id: &str) -> ApiResult<Party> {
    visible_owner(Contacts::new(r).party(id)?, viewer)
}

fn visible_owner(p: Option<Party>, viewer: &Viewer) -> ApiResult<Party> {
    let n = p.as_ref().map(|p| noun(&p.kind)).unwrap_or("联系人");
    let p =
        p.filter(|p| p.status == "active" && matches!(p.kind.as_str(), "contact" | "org" | "team"));
    own(p, viewer, n)
}

/// An account of the viewer's workspace whose owner the viewer can see; `404 没有这个账号` otherwise.
/// Can an account of this party have a connection (“我”, the own organization, a team)?
pub fn may_connect(p: &Party) -> bool {
    p.is_me() || p.is_self_org() || p.kind == "team" || p.contact_kind.as_deref() == Some("bot")
}

// ---------------------------------------------------------------- shapes

/// Generic external-channel system id whose connections declare their real platform in
/// `connections.config.platform`.
pub const EXT_WS_SYSTEM: &str = "ext_ws";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SystemRef {
    pub id: String,
    pub name: String,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PartyRef {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub is_me: bool,
}

/// One handle stored in `account_handles` for an account.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AccountHandleOut {
    pub handle: String,
    /// `true` when this handle is an opaque machine/platform identifier rather than a
    /// human-readable address or username.
    pub opaque: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
}

/// Connection summary on [`AccountOut`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AccountConnectionOut {
    pub id: String,
    pub status: String,
    pub caps: Vec<String>,
    pub last_sync: Option<i64>,
    pub adapter: String,
    /// `self` | `bot` | `app` | `account`
    pub identity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_name: Option<String>,
}

/// `AccountOut`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AccountOut {
    pub id: String,
    pub system: SystemRef,
    pub party: PartyRef,
    pub kind: String,
    /// The display form (`•••• 4821` for a card).
    pub handle: String,
    /// `true` when `handle` is an opaque platform/machine identifier rather than a readable
    /// address or username.
    pub handle_opaque: bool,
    /// All handles attached to this account (`account_handles`), primary first.
    pub handles: Vec<AccountHandleOut>,
    pub display_name: String,
    /// Human-readable primary label (never an opaque raw ID when a readable name is known).
    pub label: String,
    pub verified: bool,
    pub confidence: f64,
    pub source: String,
    pub source_label: String,
    pub connection: Option<AccountConnectionOut>,
    pub vault_items: Vec<ItemRef>,
    pub revision: i64,
}

/// Workspace-scoped resolver that maps generic plugin (`ext_ws`) accounts to their declared
/// platform system without per-row connection/system N+1 lookups.
pub struct PlatformResolver {
    ws: String,
    conns_by_account: HashMap<String, ConnRow>,
    realm_platforms: HashMap<String, String>,
    systems: HashMap<String, SystemRef>,
}

/// Lower rank wins when multiple connections share a realm or account: healthy active connections
/// beat degraded ones, and any non-revoked connection beats a revoked one.
fn connection_rank(conn: &ConnRow) -> u8 {
    match conn.status.as_str() {
        "ok" => 0,
        "revoked" => 2,
        _ => 1,
    }
}

impl PlatformResolver {
    pub fn load(r: &mut impl Read, ws: &str) -> ApiResult<Self> {
        let mut conns = Connections(r).list(ws)?;
        conns.sort_by(|a, b| {
            connection_rank(a)
                .cmp(&connection_rank(b))
                .then_with(|| a.id.cmp(&b.id))
        });
        let mut conns_by_account = HashMap::new();
        let mut realm_platforms = HashMap::new();
        for conn in conns {
            if let Some(platform) = declared_platform(&conn)
                && let Some(realm) = conn
                    .config
                    .get("realm")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
            {
                realm_platforms
                    .entry(realm.to_string())
                    .or_insert_with(|| platform.to_string());
            }
            conns_by_account
                .entry(conn.account_id.clone())
                .or_insert(conn);
        }
        let mut systems = HashMap::new();
        for s in Systems(r).all(ws)? {
            systems.insert(
                s.id.clone(),
                SystemRef {
                    name: crate::shown::system_name(&s.id, s.builtin, &s.name),
                    id: s.id,
                    kind: s.kind,
                },
            );
        }
        Ok(Self {
            ws: ws.to_string(),
            conns_by_account,
            realm_platforms,
            systems,
        })
    }

    pub fn system_ref(&self, id: &str) -> SystemRef {
        self.systems.get(id).cloned().unwrap_or_else(|| SystemRef {
            id: id.to_string(),
            name: id.to_string(),
            kind: "other".into(),
        })
    }

    pub fn connection_out(
        &self,
        account_id: &str,
        conns: &ConnectionService,
    ) -> Option<AccountConnectionOut> {
        self.conns_by_account
            .get(account_id)
            .map(|conn| connection_out(conn, conns))
    }

    /// Resolves the platform system for `a`: for generic `ext_ws` accounts, checks (1) the
    /// account's own connection `config.platform`, (2) any workspace connection sharing the handle
    /// realm, and (3) `space_members` → `space_identities.platform` for contacts or disconnected
    /// accounts. Falls back to `a.system_id` when no known platform is declared.
    pub fn resolve_system(&self, r: &mut impl Read, a: &Account) -> ApiResult<SystemRef> {
        if a.system_id == EXT_WS_SYSTEM {
            if let Some(conn) = self.conns_by_account.get(&a.id)
                && let Some(p) = declared_platform(conn)
                && let Some(sys) = self.systems.get(p)
            {
                return Ok(sys.clone());
            }
            if let Some(realm) = crate::accounts::ext_ws_realm(&a.handle)
                && let Some(p) = self.realm_platforms.get(realm)
                && let Some(sys) = self.systems.get(p)
            {
                return Ok(sys.clone());
            }
            if let Some(p) =
                steve_store::channel_spaces::registration::account_platform(r, &self.ws, &a.id)?
                && p != EXT_WS_SYSTEM
                && let Some(sys) = self.systems.get(&p)
            {
                return Ok(sys.clone());
            }
        }
        Ok(self.system_ref(&a.system_id))
    }
}

fn declared_platform(conn: &ConnRow) -> Option<&str> {
    conn.config
        .get(crate::accounts::connections::PLATFORM_KEY)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty() && *p != EXT_WS_SYSTEM)
}

fn connection_identity(conn: &ConnRow) -> String {
    if let Some(id) = conn
        .config
        .get("identity")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return id.to_string();
    }
    match conn.adapter.as_str() {
        "ext_ws" | "feishu_user" => "self".into(),
        "ext_ws.bot" | "feishu_app" => "bot".into(),
        "github_app" => "app".into(),
        _ => "account".into(),
    }
}

fn connection_out(conn: &ConnRow, conns: &ConnectionService) -> AccountConnectionOut {
    let plugin_id = conn
        .config
        .get("plugin_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let tenant_name = conn
        .config
        .get("tenant_name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !crate::accounts::looks_like_handle(s))
        .map(str::to_string);
    AccountConnectionOut {
        id: conn.id.clone(),
        status: conn.status.clone(),
        caps: conns.effective_caps(conn),
        last_sync: conn.last_sync,
        adapter: conn.adapter.clone(),
        identity: connection_identity(conn),
        plugin_id,
        tenant_name,
    }
}

/// Human-readable primary label for an account: prefers the account's own readable display name,
/// then a non-opaque handle, then the owning party's readable name; returns empty if none exist.
/// Rejects values matching [`crate::accounts::matches_raw_handle`] against primary and secondary
/// handles (including qualified `:value` tails).
pub fn readable_label<'a>(
    a: &Account,
    party_name: &str,
    handle_opaque: bool,
    extra_handles: impl IntoIterator<Item = &'a str>,
) -> String {
    let extra: Vec<&str> = extra_handles.into_iter().collect();
    let handles = || {
        [a.handle_display.as_str(), a.handle.as_str()]
            .into_iter()
            .filter(|h| !h.trim().is_empty())
            .chain(extra.iter().copied())
    };

    let dn = a.display_name.trim();
    if !dn.is_empty() && !crate::accounts::matches_raw_handle(dn, handles()) {
        return dn.to_string();
    }
    if !handle_opaque {
        let h = a.handle_display.trim();
        if !h.is_empty() {
            return h.to_string();
        }
    }
    let pn = party_name.trim();
    if !pn.is_empty() && !crate::accounts::matches_raw_handle(pn, handles()) {
        return pn.to_string();
    }
    String::new()
}

/// Like [`readable_label`], and when an opaque account falls back to `party_name` also rejects a
/// `party_name` that equals a raw handle (or `:value` tail) of another active opaque account on
/// the same party.
pub fn resolve_readable_label<'a>(
    r: &mut impl Read,
    a: &Account,
    party_name: &str,
    handle_opaque: bool,
    extra_handles: impl IntoIterator<Item = &'a str>,
) -> ApiResult<String> {
    let extra: Vec<&str> = extra_handles.into_iter().collect();
    let label = readable_label(a, party_name, handle_opaque, extra.iter().copied());
    if !handle_opaque || label.is_empty() {
        return Ok(label);
    }
    let dn = a.display_name.trim();
    let from_party = label == party_name.trim() && dn != label;
    if !from_party {
        return Ok(label);
    }
    for other in steve_store::Accounts(r).of_party(&a.workspace_id, &a.party_id)? {
        if other.id == a.id || other.status != "active" {
            continue;
        }
        if !crate::accounts::is_opaque_handle(&other.family, &other.handle_display) {
            continue;
        }
        let handles = Accounts(r).handles_of(&other.id)?;
        let iter = [other.handle_display.as_str(), other.handle.as_str()]
            .into_iter()
            .chain(handles.iter().map(|(h, _)| h.as_str()));
        if crate::accounts::matches_raw_handle(&label, iter) {
            return Ok(String::new());
        }
    }
    Ok(label)
}

fn account_handles_out(
    r: &mut impl Read,
    a: &Account,
    handle_opaque: bool,
) -> ApiResult<Vec<AccountHandleOut>> {
    if a.family == "card" {
        return Ok(vec![AccountHandleOut {
            handle: a.handle_display.clone(),
            opaque: false,
            connection_id: None,
        }]);
    }
    let mut handles: Vec<AccountHandleOut> = Accounts(r)
        .handles_of(&a.id)?
        .into_iter()
        .map(|(handle, connection_id)| AccountHandleOut {
            opaque: crate::accounts::is_opaque_handle(&a.family, &handle),
            handle,
            connection_id,
        })
        .collect();
    if handles.is_empty() && !a.handle_display.trim().is_empty() {
        handles.push(AccountHandleOut {
            handle: a.handle_display.clone(),
            opaque: handle_opaque,
            connection_id: None,
        });
    }
    Ok(handles)
}

fn out(
    r: &mut impl Read,
    viewer: &Viewer,
    platforms: &PlatformResolver,
    conns: &ConnectionService,
    a: &Account,
) -> ApiResult<AccountOut> {
    let system = platforms.resolve_system(r, a)?;
    out_with_system(r, viewer, platforms, conns, a, system)
}

fn out_with_system(
    r: &mut impl Read,
    viewer: &Viewer,
    platforms: &PlatformResolver,
    conns: &ConnectionService,
    a: &Account,
    system: SystemRef,
) -> ApiResult<AccountOut> {
    let party = match steve_store::Contacts::new(r).party(&a.party_id)? {
        Some(p) => PartyRef {
            is_me: p.is_me() && p.user_id.as_deref() == Some(viewer.user.as_str()),
            id: p.id,
            name: p.name,
            kind: p.kind,
        },
        None => PartyRef {
            id: a.party_id.clone(),
            name: String::new(),
            kind: "contact".into(),
            is_me: false,
        },
    };
    let handle_opaque = crate::accounts::is_opaque_handle(&a.family, &a.handle_display);
    let handles = account_handles_out(r, a, handle_opaque)?;
    let label = resolve_readable_label(
        r,
        a,
        &party.name,
        handle_opaque,
        handles.iter().map(|h| h.handle.as_str()),
    )?;
    Ok(AccountOut {
        id: a.id.clone(),
        system,
        party,
        kind: a.kind.clone(),
        handle: a.handle_display.clone(),
        handle_opaque,
        handles,
        display_name: if a.display_name.is_empty() {
            a.handle_display.clone()
        } else {
            a.display_name.clone()
        },
        label,
        verified: a.verified,
        confidence: a.confidence,
        source: a.source.clone(),
        source_label: crate::shown::source_label(&a.source_label),
        connection: platforms.connection_out(&a.id, conns),
        vault_items: steve_store::vault_items::VaultItems(r).account_items(&a.id, &viewer.user)?,
        revision: a.revision,
    })
}

// ---------------------------------------------------------------- reads

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AccountsParams {
    pub party: Option<String>,
    pub scope: Option<String>,
    pub system: Option<String>,
}

/// `GET /accounts?party=&scope=mine|company|others&system=`.
pub fn list(
    m: &Modules,
    conns: &ConnectionService,
    who: &Caller,
    p: AccountsParams,
) -> ApiResult<Vec<AccountOut>> {
    let (viewer, me) = start(m, who)?;
    let some = |s: Option<String>| s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let scope = some(p.scope);
    if let Some(s) = &scope {
        Check::new()
            .one_of("scope", s, &["mine", "company", "others"])
            .done()?;
    }
    m.store.read::<_, steve_store::StoreError>(|r| {
        Ok(list_in(
            r,
            conns,
            who,
            some(p.party),
            some(p.system),
            scope,
            viewer,
            me,
        ))
    })?
}

#[allow(clippy::too_many_arguments)]
fn list_in(
    r: &mut impl Read,
    conns: &ConnectionService,
    who: &Caller,
    party: Option<String>,
    system: Option<String>,
    scope: Option<String>,
    viewer: Viewer,
    me: Party,
) -> ApiResult<Vec<AccountOut>> {
    let mut f = AccountQuery::default();
    if let Some(party) = party {
        let id = if party == "me" { me.id.clone() } else { party };
        let p = steve_store::Contacts::new(r)
            .party(&id)?
            .filter(|p| p.status != "deleted");
        let n = p.as_ref().map(|p| noun(&p.kind)).unwrap_or("联系人");
        f.party = Some(own(p, &viewer, n)?.id);
    }
    let self_org = steve_store::Contacts::new(r).own_org(&who.ws)?;
    match scope.as_deref() {
        Some("mine") => f.party = Some(me.id.clone()),
        Some("company") => match &self_org {
            Some(o) => f.party = Some(o.id.clone()),
            None => return Ok(Vec::new()),
        },
        Some("others") => {
            f.not_parties.push(me.id.clone());
            f.not_parties.extend(self_org.map(|o| o.id));
        }
        _ => {}
    }
    if let Some(want) = system.as_deref() {
        f.systems = if want == EXT_WS_SYSTEM {
            vec![EXT_WS_SYSTEM.into()]
        } else {
            vec![want.to_string(), EXT_WS_SYSTEM.into()]
        };
    }
    let platforms = PlatformResolver::load(r, &who.ws)?;
    let rows = steve_store::Accounts(r).list(&viewer, &f)?;
    let mut outs = Vec::with_capacity(rows.len());
    for a in &rows {
        let resolved = platforms.resolve_system(r, a)?;
        if system.as_deref().is_some_and(|want| resolved.id != want) {
            continue;
        }
        outs.push(out_with_system(r, &viewer, &platforms, conns, a, resolved)?);
    }
    Ok(outs)
}

/// `GET /accounts/:id`.
pub fn get(
    m: &Modules,
    conns: &ConnectionService,
    who: &Caller,
    id: &str,
) -> ApiResult<AccountOut> {
    let (viewer, _) = start(m, who)?;
    m.store
        .read::<_, steve_store::StoreError>(|r| Ok(get_in(r, conns, &viewer, id)))?
}

fn get_in(
    r: &mut impl Read,
    conns: &ConnectionService,
    viewer: &Viewer,
    id: &str,
) -> ApiResult<AccountOut> {
    let a = own_account(r, viewer, id)?;
    let platforms = PlatformResolver::load(r, &viewer.ws)?;
    out(r, viewer, &platforms, conns, &a)
}

pub fn own_account(r: &mut impl Read, viewer: &Viewer, id: &str) -> ApiResult<Account> {
    let a = steve_store::Accounts(r)
        .get(id)?
        .filter(|a| a.workspace_id == viewer.ws)
        .ok_or_else(|| ApiError::not_found("账号"))?;
    let visible = steve_store::Contacts::new(r)
        .party(&a.party_id)?
        .is_some_and(|p| p.status != "deleted" && viewer.sees(&p.visibility, &p.created_by));
    if !visible {
        return Err(ApiError::not_found("账号"));
    }
    Ok(a)
}

/// `GET /systems`.
pub fn systems(m: &Modules, who: &Caller) -> ApiResult<Vec<System>> {
    start(m, who)?;
    let mut xs = m.store.read(|r| Systems(r).list(&who.ws))?;
    for s in &mut xs {
        s.name = crate::shown::system_name(&s.id, s.builtin, &s.name);
    }
    Ok(xs)
}

// ---------------------------------------------------------------- writes

/// What recording an account needs, before normalization.
#[derive(Debug, Clone)]
pub struct Record {
    pub system_id: String,
    pub party_id: String,
    pub kind: String,
    pub handle: String,
    pub display_name: String,
    pub verified: bool,
    pub confidence: f64,
    pub source: String,
    pub source_label: String,
}

/// `409 这个账号已经记在「<主人>」名下`. The owner's name is shown only when the viewer may see it.
pub(crate) fn taken(r: &mut impl Read, viewer: &Viewer, account: &str) -> ApiResult<ApiError> {
    let owner = match Accounts(r).get(account)? {
        Some(a) => Contacts::new(r).current_party(&a.party_id)?,
        None => None,
    };
    let name = owner
        .filter(|p| viewer.sees(&p.visibility, &p.created_by))
        .map(|p| p.name)
        .unwrap_or_else(|| steve_i18n::t!("modules.accounts.someone_else"));
    Ok(ApiError::conflict(steve_i18n::t!(
        "modules.accounts.taken",
        name = name
    )))
}

pub(crate) fn record(
    w: &mut W<'_>,
    viewer: &Viewer,
    actor: &str,
    r: &Record,
) -> ApiResult<Account> {
    let system = own_system(w, &viewer.ws, &r.system_id)?;
    let h = normalize(&system, &r.handle).ok_or_else(|| ApiError::invalid("handle"))?;
    if let Some(existing) = Accounts(w).by_handle(&viewer.ws, &system.family, &h.handle)? {
        return Err(taken(w, viewer, &existing)?);
    }
    let a = Accounts(w).insert(
        &viewer.ws,
        &NewAccount {
            system_id: system.id.clone(),
            family: system.family.clone(),
            party_id: r.party_id.clone(),
            kind: r.kind.clone(),
            handle: h.handle,
            handle_display: h.display,
            display_name: r.display_name.clone(),
            verified: r.verified,
            confidence: r.confidence,
            source: r.source.clone(),
            source_label: r.source_label.clone(),
        },
    )?;
    w.audit(
        &viewer.ws,
        actor,
        "account.create",
        &a.id,
        &json!({ "system": a.system_id, "party": a.party_id, "source": a.source }),
    )?;
    w.emit(account_event(&viewer.ws, &a.id));
    w.emit(party_changed(&viewer.ws, &a.party_id));
    Ok(a)
}

#[derive(Debug, Clone, Deserialize)]
pub struct NewAccountBody {
    pub system_id: String,
    pub party_id: Option<String>,
    pub kind: String,
    pub handle: String,
    pub display_name: Option<String>,
}

/// `POST /accounts`: only recorded, not connected (`source=me`).
pub fn create(
    m: &Modules,
    conns: &ConnectionService,
    who: &Caller,
    b: NewAccountBody,
) -> ApiResult<AccountOut> {
    let (viewer, me) = start(m, who)?;
    Check::new()
        .one_of("kind", &b.kind, &KINDS)
        .len("handle", b.handle.trim(), 1, 200)
        .opt_len("display_name", b.display_name.as_deref(), 0, 200)
        .done()?;
    let id = m.store.write(|w| {
        let party = match b.party_id.as_deref() {
            None | Some("me") => me.clone(),
            Some(id) => own_owner(w, &viewer, id)?,
        };
        let a = record(
            w,
            &viewer,
            &who.me,
            &Record {
                system_id: b.system_id.clone(),
                party_id: party.id,
                kind: b.kind.clone(),
                handle: b.handle.clone(),
                display_name: b
                    .display_name
                    .clone()
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                verified: true,
                confidence: 1.0,
                source: "me".into(),
                source_label: default_label("me").into(),
            },
        )?;
        w.emit(account_config_event(&viewer.ws, &a.id));
        Ok::<_, ApiError>(a.id)
    })?;
    get(m, conns, who, &id)
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AccountPatchBody {
    pub display_name: Option<String>,
    pub kind: Option<String>,
    pub party_id: Option<String>,
    pub verified: Option<bool>,
}

/// Edits an account inside a transaction. Changing the owner is a manual correction of
/// identification: the account becomes verified, audit `account.move`. Writes a revision.
pub(crate) fn patch_in(
    w: &mut W<'_>,
    viewer: &Viewer,
    actor: &str,
    id: &str,
    b: &AccountPatchBody,
) -> ApiResult<Account> {
    let a = own_account(w, viewer, id)?;
    let mut ck = Check::new();
    if let Some(k) = &b.kind {
        ck.one_of("kind", k, &KINDS);
    }
    ck.opt_len("display_name", b.display_name.as_deref(), 0, 200)
        .that("verified", b.verified != Some(false))
        .done()?;
    let owner = match &b.party_id {
        Some(p) if *p != a.party_id => {
            let p = own_owner(w, viewer, p)?;
            if Connections(w).brief(&a.id)?.is_some() && !may_connect(&p) {
                return Err(ApiError::rule(steve_i18n::t!(
                    "modules.accounts.connected_owner"
                )));
            }
            Some(p)
        }
        _ => None,
    };
    let mut patch = AccountPatch::default();
    let (mut before, mut after) = (Map::new(), Map::new());
    if let Some(d) = b.display_name.as_ref().map(|d| d.trim().to_string())
        && d != a.display_name
    {
        before.insert("display_name".into(), json!(a.display_name));
        after.insert("display_name".into(), json!(d));
        patch.display_name = Some(d);
    }
    if let Some(k) = b.kind.as_ref().filter(|k| **k != a.kind) {
        before.insert("kind".into(), json!(a.kind));
        after.insert("kind".into(), json!(k));
        patch.kind = Some(k.clone());
    }
    let verify = b.verified == Some(true) || owner.is_some();
    if verify && (!a.verified || a.confidence < 1.0) {
        before.insert("verified".into(), json!(a.verified));
        before.insert("confidence".into(), json!(a.confidence));
        after.insert("verified".into(), json!(true));
        after.insert("confidence".into(), json!(1.0));
        patch.verified = Some(true);
        patch.confidence = Some(1.0);
    }
    if let Some(p) = &owner {
        before.insert("party_id".into(), json!(a.party_id));
        after.insert("party_id".into(), json!(p.id));
        patch.party_id = Some(p.id.clone());
    }
    if patch == AccountPatch::default() {
        return Ok(a);
    }
    let version = a.revision + 1;
    Revisions(w).append(
        &viewer.ws,
        ACCOUNT,
        &a.id,
        version,
        &json!({ "before": before, "after": after }),
        actor,
    )?;
    Accounts(w).update(&a.id, &patch, Some(version))?;
    match &owner {
        Some(p) => {
            w.audit(
                &viewer.ws,
                actor,
                "account.move",
                &a.id,
                &json!({ "from": a.party_id, "to": p.id }),
            )?;
            w.emit(party_changed(&viewer.ws, &a.party_id));
            w.emit(party_changed(&viewer.ws, &p.id));
        }
        None => w.audit(
            &viewer.ws,
            actor,
            "account.update",
            &a.id,
            &json!({ "fields": after.keys().collect::<Vec<_>>() }),
        )?,
    }
    w.emit(account_event(&viewer.ws, &a.id));
    w.emit(account_config_event(&viewer.ws, &a.id));
    Accounts(w)
        .get(&a.id)?
        .ok_or_else(|| ApiError::not_found("账号"))
}

/// `PATCH /accounts/:id`.
pub fn patch(
    m: &Modules,
    conns: &ConnectionService,
    who: &Caller,
    id: &str,
    b: AccountPatchBody,
) -> ApiResult<AccountOut> {
    let (viewer, _) = start(m, who)?;
    m.store.write(|w| patch_in(w, &viewer, &who.me, id, &b))?;
    get(m, conns, who, id)
}

/// Removes an account inside a transaction: refused while connected, its vault items stay unlinked.
pub(crate) fn delete_in(w: &mut W<'_>, ws: &str, actor: &str, a: &Account) -> ApiResult<()> {
    if Connections(w).brief(&a.id)?.is_some() {
        return Err(ApiError::conflict(steve_i18n::t!(
            "modules.accounts.disconnect_first"
        )));
    }
    Accounts(w).delete(&a.id)?;
    w.audit(
        ws,
        actor,
        "account.delete",
        &a.id,
        &json!({ "system": a.system_id, "party": a.party_id }),
    )?;
    w.emit(account_event(ws, &a.id));
    w.emit(account_config_event(ws, &a.id));
    w.emit(party_changed(ws, &a.party_id));
    Ok(())
}

/// `DELETE /accounts/:id`.
pub fn delete(m: &Modules, who: &Caller, id: &str) -> ApiResult<()> {
    let (viewer, _) = start(m, who)?;
    m.store.write(|w| {
        let a = own_account(w, &viewer, id)?;
        delete_in(w, &who.ws, &who.me, &a)
    })
}

// ---------------------------------------------------------------- match rules

/// `GET /match-rules`.
pub fn rules(m: &Modules, who: &Caller) -> ApiResult<Vec<MatchRule>> {
    start(m, who)?;
    Ok(m.store.read(|r| MatchRules(r).list(&who.ws))?)
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RuleConfigPatch {
    pub same_org_only: Option<bool>,
    pub exclude: Option<Vec<String>>,
    pub min_len: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RulePatch {
    pub enabled: Option<bool>,
    pub config: Option<RuleConfigPatch>,
}

/// `PATCH /match-rules/:id`: `exclude` ≤50 prefixes (stored lower case, unique), `min_len` 1..10.
pub fn patch_rule(m: &Modules, who: &Caller, id: &str, b: RulePatch) -> ApiResult<MatchRule> {
    start(m, who)?;
    let exclude = b.config.as_ref().and_then(|c| c.exclude.clone()).map(|xs| {
        let mut out: Vec<String> = Vec::new();
        for x in xs.into_iter().map(|x| x.trim().to_lowercase()) {
            if !out.contains(&x) {
                out.push(x);
            }
        }
        out
    });
    let mut ck = Check::new();
    if let Some(xs) = &exclude {
        ck.list("config.exclude", xs, 50, 64);
    }
    if let Some(n) = b.config.as_ref().and_then(|c| c.min_len) {
        ck.that("config.min_len", (1..=10).contains(&n));
    }
    ck.done()?;
    m.store.write(|w| {
        let r = MatchRules(w)
            .get(id)?
            .filter(|r| r.workspace_id == who.ws)
            .ok_or_else(|| ApiError::not_found("规则"))?;
        let mut config = r.config.clone();
        if let Some(c) = &b.config {
            if let Some(v) = c.same_org_only {
                config.same_org_only = v;
            }
            if let Some(v) = c.min_len {
                config.min_len = v;
            }
        }
        if let Some(xs) = &exclude {
            config.exclude = xs.clone();
        }
        let enabled = b.enabled.unwrap_or(r.enabled);
        MatchRules(w).update(&r.id, enabled, &config)?;
        w.audit(
            &who.ws,
            &who.me,
            "match_rule.update",
            &r.id,
            &json!({ "enabled": enabled, "config": config }),
        )?;
        MatchRules(w)
            .get(&r.id)?
            .ok_or_else(|| ApiError::not_found("规则"))
    })
}
