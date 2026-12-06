//! 接入 (integrations): every provider Steve can connect, the connections under each, and what each
//! connection can do — per capability area (渠道, 文档/知识库, 日历, 任务, 邮件, 代码仓库, 通讯录…)
//! one of 已开启 / 缺权限 / 已关闭 / 规划中.
//!
//! The areas are a coarser, user-facing grouping of the capability codes of [`super::CAPS`]: an
//! adapter describes itself with [`super::ConnectionProvider::integration`] (default: derived from
//! its caps), including the areas it only plans to support and, per area, the provider-side scopes it
//! needs. A connection's state comes from its enabled caps, the caps its granted scopes allow
//! (`available_caps`), and the permission check `verify` stored in `connections.config.permissions`
//! (`[{scope, status}]`, status `missing` = 未开通). Nothing here talks to a provider.

use std::collections::HashMap;
use std::time::Instant;

use serde::Serialize;
use serde_json::Value;

use super::provider::{AuthKind, ConnectionProvider, FieldOut, Pairing, fields_shown};
use super::repo::ConnRow;
use super::service::{Connections, HealthOut};
use crate::Caller;
use crate::accounts::repo::Account;
use crate::vault::VaultResult;

/// The capability areas, in display order: `(id, label)`.
pub const AREAS: [(&str, &str); 11] = [
    ("channel", "渠道"),
    ("send_as_you", "以你的名义发送"),
    ("docs", "文档/知识库"),
    ("sheets", "表格/多维表格"),
    ("calendar", "日历"),
    ("tasks", "任务"),
    ("approval", "审批"),
    ("minutes", "妙记"),
    ("mail", "邮件"),
    ("repo", "代码仓库"),
    ("directory", "通讯录"),
];

/// Canonical top-level capability domains in display order: `(domain_id, member_areas)`.
/// Every capability area maps deterministically to one domain so Connections views never branch on
/// vendor names.
pub const DOMAINS: [(&str, &[&str]); 7] = [
    ("im", &["channel", "send_as_you"]),
    ("calendar", &["calendar"]),
    ("docs", &["docs", "sheets"]),
    ("directory", &["directory"]),
    ("mail", &["mail"]),
    ("repo", &["repo"]),
    ("tasks", &["tasks", "approval", "minutes"]),
];

/// Canonical capability domain of an area (`channel` / `send_as_you` -> `Some("im")`, etc.).
/// Returns `None` for unknown area identifiers instead of silently bucketing them into `"im"`.
pub fn domain_of_area(area: &str) -> Option<&'static str> {
    for (domain, areas) in DOMAINS {
        if areas.contains(&area) {
            return Some(domain);
        }
    }
    None
}

/// The area a capability code belongs to (`events` has none: it feeds the others).
pub fn area_of(cap: &str) -> Option<&'static str> {
    if cap == "msg.send_as_user" || cap == "im.send" || cap == "im.react" || cap == "im.recall" {
        return Some("send_as_you");
    }
    match cap.split('.').next().unwrap_or("") {
        "msg" | "im" => Some("channel"),
        "mail" => Some("mail"),
        "cal" | "calendar" => Some("calendar"),
        "directory" => Some("directory"),
        "repo" => Some("repo"),
        "doc" | "docs" | "search" => Some("docs"),
        "sheet" | "sheets" => Some("sheets"),
        "task" | "tasks" => Some("tasks"),
        "approval" | "approvals" => Some("approval"),
        "minutes" | "meeting" | "meetings" | "okr" => Some("minutes"),
        _ => None,
    }
}

/// One provider-side permission an area needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScopeSpec {
    pub scope: String,
    /// What Steve uses it for (Chinese).
    pub purpose: String,
    /// Without it the area doesn't work (`false`: 建议 / 可选).
    pub required: bool,
}

impl ScopeSpec {
    pub fn new(scope: impl Into<String>, purpose: impl Into<String>, required: bool) -> Self {
        Self {
            scope: scope.into(),
            purpose: purpose.into(),
            required,
        }
    }
}

/// One area an adapter supports today or plans to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CapSpec {
    /// An id of [`AREAS`].
    pub area: String,
    /// The connection caps that make it live (any one is enough); empty when planned.
    pub caps: Vec<String>,
    /// What to enable at the provider for it, for the setup checklist.
    pub scopes: Vec<ScopeSpec>,
    /// Not built yet: shown as 规划中, never as available.
    pub planned: bool,
    /// What it covers, shown under the area (Chinese).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl CapSpec {
    /// A supported area live through `caps`.
    pub fn supported(area: &str, caps: &[&str]) -> Self {
        Self {
            area: area.into(),
            caps: caps.iter().map(|c| c.to_string()).collect(),
            scopes: Vec::new(),
            planned: false,
            note: None,
        }
    }
    /// A planned area.
    pub fn planned(area: &str, note: &str) -> Self {
        Self {
            area: area.into(),
            caps: Vec::new(),
            scopes: Vec::new(),
            planned: true,
            note: (!note.is_empty()).then(|| note.to_string()),
        }
    }
    pub fn with_scopes(mut self, scopes: Vec<ScopeSpec>) -> Self {
        self.scopes = scopes;
        self
    }
    pub fn with_note(mut self, note: &str) -> Self {
        self.note = Some(note.into());
        self
    }
}

/// How an adapter presents itself on the 接入 page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Integration {
    /// The provider it belongs to (`feishu`, `github`, `mail`): adapters of one provider are listed
    /// together.
    pub provider: String,
    pub provider_name: String,
    /// Whose identity a connection is: `bot` (an app's bot), `self` (you), `app` (an installed app),
    /// `account` (a mailbox or other account).
    pub identity: String,
    pub capabilities: Vec<CapSpec>,
}

impl Integration {
    /// The default: provider = system, one supported area per cap family.
    pub fn from_caps(system: &str, name: &str, caps: &[&'static str]) -> Self {
        let mut out: Vec<CapSpec> = Vec::new();
        for c in caps {
            let Some(area) = area_of(c) else { continue };
            match out.iter_mut().find(|s| s.area == area) {
                Some(s) => s.caps.push(c.to_string()),
                None => out.push(CapSpec::supported(area, &[c])),
            }
        }
        Self {
            provider: system.into(),
            provider_name: name.into(),
            identity: "account".into(),
            capabilities: out,
        }
    }
}

/// `connections.config` key naming the provider a connection's service reaches when its adapter is
/// a generic one (a channel service's hello `platform`): the connection is listed under that
/// provider, as one more identity of it, when an adapter of this Hub presents the provider.
pub const PLATFORM_KEY: &str = "platform";

/// The provider a connection is listed under: its adapter's, or the one its `config` names
/// ([`PLATFORM_KEY`]) when an adapter presents that provider (`known`: id → name).
pub fn listed_under(i: &mut Integration, config: &Value, known: &[(String, String)]) {
    let Some(p) = config.get(PLATFORM_KEY).and_then(Value::as_str) else {
        return;
    };
    if p == i.provider {
        return;
    }
    if let Some((id, name)) = known.iter().find(|(id, _)| id == p) {
        i.provider = id.clone();
        i.provider_name = name.clone();
    }
}

/// Display order of the known providers; others follow in registration order.
const ORDER: [&str; 3] = ["feishu", "github", "mail"];

// ---------------------------------------------------------------- shapes

/// `GET /connections/integrations`.
#[derive(Debug, Clone, Serialize)]
pub struct IntegrationsOut {
    pub areas: Vec<AreaOut>,
    /// Canonical capability domains in display order.
    pub domains: Vec<DomainOut>,
    pub providers: Vec<ProviderOut>,
    /// The same connections as installation → identity → capability.
    pub installations: Vec<InstallationOut>,
    /// `<origin>/auth/connect/callback` for every public origin: the redirect URI to register.
    pub callback_urls: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DomainOut {
    pub id: &'static str,
    pub label: String,
    pub areas: Vec<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AreaOut {
    pub id: &'static str,
    pub label: String,
}

/// An area's label in the request's language ([`AREAS`] holds the zh-CN one).
fn area_label(id: &str) -> String {
    use steve_i18n::t;
    match id {
        "channel" => t!("modules.integration.area.channel"),
        "send_as_you" => t!("modules.integration.area.send_as_you"),
        "docs" => t!("modules.integration.area.docs"),
        "sheets" => t!("modules.integration.area.sheets"),
        "calendar" => t!("modules.integration.area.calendar"),
        "tasks" => t!("modules.integration.area.tasks"),
        "approval" => t!("modules.integration.area.approval"),
        "minutes" => t!("modules.integration.area.minutes"),
        "mail" => t!("modules.integration.area.mail"),
        "repo" => t!("modules.integration.area.repo"),
        "directory" => t!("modules.integration.area.directory"),
        x => x.to_string(),
    }
}

/// A canonical capability domain's label in the request's language.
fn domain_label(id: &str) -> String {
    use steve_i18n::t;
    match id {
        "im" => t!("modules.integration.domain.im"),
        "calendar" => t!("modules.integration.domain.calendar"),
        "docs" => t!("modules.integration.domain.docs"),
        "directory" => t!("modules.integration.domain.directory"),
        "mail" => t!("modules.integration.domain.mail"),
        "repo" => t!("modules.integration.domain.repo"),
        "tasks" => t!("modules.integration.domain.tasks"),
        x => x.to_string(),
    }
}

/// Owner party of a connection's account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OwnerRef {
    pub party_id: String,
    pub name: String,
    pub is_me: bool,
}

/// Real linked objects a connection currently serves within one capability domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LinkedSummary {
    pub domain: &'static str,
    pub count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errors: Option<u64>,
    pub href: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderOut {
    pub id: String,
    pub name: String,
    /// `supported`: this Hub has an adapter (only those are listed).
    pub status: &'static str,
    pub adapters: Vec<AdapterInfo>,
    /// Every area of the provider: `supported` when an adapter offers it today, else `planned`.
    pub areas: Vec<ProviderArea>,
    pub connections: Vec<ConnectionInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderArea {
    pub area: String,
    pub state: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdapterInfo {
    pub id: String,
    pub name: String,
    pub identity: String,
    pub auth: AuthKind,
    /// The device flow is offered.
    pub device: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fields: Option<Vec<FieldOut>>,
    pub capabilities: Vec<CapSpec>,
    /// The connections it pairs with ([`ConnectionProvider::pairing`]); `null` when it does not.
    pub pairing: Option<Pairing>,
    /// What its channel side declares (mode, features, `receive`, `start`…); `null` for an adapter
    /// that is not a channel side.
    pub channel: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConnectionInfo {
    pub id: String,
    pub account_id: String,
    pub adapter: String,
    pub adapter_name: String,
    pub provider: String,
    pub provider_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
    pub identity: String,
    pub name: String,
    pub handle: String,
    /// `connections.status`: `ok | reauth | error | paused | revoked`.
    pub status: String,
    pub health: HealthOut,
    pub last_sync: Option<i64>,
    pub caps: Vec<String>,
    pub available_caps: Vec<String>,
    pub capabilities: Vec<CapState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<OwnerRef>,
    /// Structured platform tenant or installation target owned by this connection itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked: Vec<LinkedSummary>,
    /// A warning `verify` left (Feishu: no refresh token).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// Provider-specific facts for the page ([`ConnectionProvider::integration_detail`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
    /// The Hub has its adapter. One that is not installed shows 适配器未安装: it can be
    /// disconnected, not tested or re-authorized; its tokens are not refreshed meanwhile.
    pub installed: bool,
}

/// One installation of a provider: a Feishu self-built app, a GitHub App, a mailbox. Steve works
/// through it as itself (`steve`) and/or on your behalf (`you`).
#[derive(Debug, Clone, Serialize)]
pub struct InstallationOut {
    /// The connection that holds it (Feishu: the app bot's).
    pub id: String,
    pub provider: String,
    pub provider_name: String,
    /// The app's or account's name.
    pub name: String,
    /// The worst connection status among its identities (`ok` when all are).
    pub status: String,
    /// Permissions missing over all identities (distinct scopes): what the areas need plus what the
    /// provider reports 未开通 (`detail.missing`, any level).
    pub missing: usize,
    /// Steve itself first, then you.
    pub identities: Vec<IdentityOut>,
}

/// One identity of an installation: its connection with the state of every capability.
#[derive(Debug, Clone, Serialize)]
pub struct IdentityOut {
    /// `steve` (an app's bot, an installed app) or `you` (your account, your grant).
    pub kind: &'static str,
    pub connection: ConnectionInfo,
}

/// `steve` for the bot and installed-app identities, `you` for the rest.
pub fn identity_kind(identity: &str) -> &'static str {
    match identity {
        "bot" | "app" => "steve",
        _ => "you",
    }
}

const STATUS_RANK: [&str; 5] = ["ok", "paused", "error", "reauth", "revoked"];

/// The installation a connection belongs to (one app of a provider, with up
/// to two identities — Steve itself and you): the id of the connection that holds it. A connection
/// that names its app's connection (`config.app_connection`: your Feishu user connection points at
/// the app's) is an identity of that installation; every other connection is one of its own.
///
/// The one rule: the 接入 page groups by it, and channel spaces are one per (installation, chat)
/// (`steve_channels::spaces::installation_of`; migration 019 applied it to the rows then).
pub fn installation_key(connection_id: &str, config: &Value) -> String {
    config
        .get("app_connection")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(connection_id)
        .to_string()
}

/// Groups connections (with their installation key) into installations.
pub fn installations(conns: Vec<(String, String, String, ConnectionInfo)>) -> Vec<InstallationOut> {
    // (installation key, provider, provider name, connection)
    let mut out: Vec<InstallationOut> = Vec::new();
    for (key, provider, provider_name, c) in conns {
        let k = match out.iter().position(|x| x.id == key) {
            Some(k) => k,
            None => {
                out.push(InstallationOut {
                    id: key,
                    provider,
                    provider_name,
                    name: String::new(),
                    status: "ok".into(),
                    missing: 0,
                    identities: Vec::new(),
                });
                out.len() - 1
            }
        };
        out[k].identities.push(IdentityOut {
            kind: identity_kind(&c.identity),
            connection: c,
        });
    }
    for x in &mut out {
        x.identities.sort_by_key(|i| i.kind != "steve");
        let holder = x
            .identities
            .iter()
            .find(|i| i.connection.id == x.id)
            .or(x.identities.first());
        x.name = holder
            .map(|i| i.connection.name.clone())
            .unwrap_or_default();
        let rank = |s: &str| STATUS_RANK.iter().position(|r| *r == s).unwrap_or(2);
        x.status = x
            .identities
            .iter()
            .map(|i| i.connection.status.as_str())
            .max_by_key(|s| rank(s))
            .unwrap_or("ok")
            .to_string();
        let mut missing: Vec<String> = Vec::new();
        for i in &x.identities {
            let c = &i.connection;
            let caps = c
                .capabilities
                .iter()
                .flat_map(|s| s.missing_scopes.iter().cloned());
            let found = c
                .detail
                .as_ref()
                .and_then(|d| d.get("missing"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|r| r.get("scope").and_then(Value::as_str).map(String::from));
            for s in caps.chain(found) {
                let s = format!("{}:{s}", i.kind);
                if !missing.contains(&s) {
                    missing.push(s);
                }
            }
        }
        x.missing = missing.len();
    }
    out
}

/// One area of one connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CapState {
    pub area: String,
    /// `on` 已开启 · `missing` 缺权限 · `off` 已关闭（你关掉的）· `planned` 规划中.
    pub state: &'static str,
    /// Required scopes not granted (`missing`).
    pub missing_scopes: Vec<String>,
    /// Suggested or optional scopes not granted (the area works without them).
    pub suggested_scopes: Vec<String>,
    /// The caps of the area that are live.
    pub caps: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

// ---------------------------------------------------------------- the state of a connection

/// `config.permissions` rows by status: (missing, granted). `None` when `verify` stored no check.
fn checks(config: &Value) -> Option<(Vec<String>, Vec<String>)> {
    let rows = config.get("permissions")?.as_array()?;
    let mut missing = Vec::new();
    let mut granted = Vec::new();
    for r in rows {
        let Some(scope) = r.get("scope").and_then(Value::as_str) else {
            continue;
        };
        match r.get("status").and_then(Value::as_str) {
            Some("missing") => missing.push(scope.to_string()),
            Some("granted") => granted.push(scope.to_string()),
            _ => {}
        }
    }
    Some((missing, granted))
}

/// The state of one area for a connection with `enabled` caps, `available` caps (what its grant
/// allows) and the stored permission check in `config`.
pub fn cap_state(
    spec: &CapSpec,
    enabled: &[String],
    available: &[String],
    config: &Value,
) -> CapState {
    let mut out = CapState {
        area: spec.area.clone(),
        state: "planned",
        missing_scopes: Vec::new(),
        suggested_scopes: Vec::new(),
        caps: Vec::new(),
        note: spec.note.clone(),
    };
    if spec.planned {
        return out;
    }
    let check = checks(config);
    if let Some((missing, _)) = &check {
        for s in &spec.scopes {
            if missing.contains(&s.scope) {
                if s.required {
                    out.missing_scopes.push(s.scope.clone());
                } else {
                    out.suggested_scopes.push(s.scope.clone());
                }
            }
        }
    }
    let allowed: Vec<&String> = spec.caps.iter().filter(|c| available.contains(c)).collect();
    out.caps = allowed
        .iter()
        .filter(|c| enabled.contains(c))
        .map(|c| c.to_string())
        .collect();
    out.state = if !out.missing_scopes.is_empty() {
        "missing"
    } else if allowed.is_empty() {
        // the grant doesn't allow any of it: name what wasn't granted (all required ones when the
        // provider didn't tell what it granted)
        let granted = check.map(|(_, g)| g).unwrap_or_default();
        out.missing_scopes = spec
            .scopes
            .iter()
            .filter(|s| s.required && !granted.contains(&s.scope))
            .map(|s| s.scope.clone())
            .collect();
        "missing"
    } else if out.caps.is_empty() {
        "off"
    } else {
        "on"
    };
    out
}

#[derive(Default)]
struct ConnFacts {
    owner: Option<OwnerRef>,
    tenant_is_personal: bool,
    tenant_name: Option<String>,
    spaces: u64,
    cal_total: u64,
    cal_enabled: u64,
    cal_errors: u64,
    repo_total: u64,
    repo_enabled: u64,
    mail_folders: u64,
    mail_unread: u64,
    teams: u64,
}

fn plugin_id_of(config: &Value) -> Option<String> {
    config
        .get("plugin_id")
        .and_then(Value::as_str)
        .or_else(|| {
            config
                .get("connector")
                .and_then(|v| v.get("id"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn config_tenant_name(config: &Value) -> Option<String> {
    config
        .get("tenant_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !crate::accounts::looks_like_handle(s))
        .map(String::from)
}

fn resolve_tenant_name(
    facts: &ConnFacts,
    provider_tenant: Option<String>,
    config: &Value,
) -> Option<String> {
    if facts.tenant_is_personal {
        return None;
    }
    facts
        .tenant_name
        .clone()
        .or(provider_tenant)
        .or_else(|| config_tenant_name(config))
}

fn has_live_area(caps: &[CapState], area: &str) -> bool {
    caps.iter().any(|c| c.area == area && c.state != "planned")
}

fn reconcile_ext_ws_capabilities(
    adapter: &str,
    config: &Value,
    facts: &ConnFacts,
    capabilities: &mut Vec<CapState>,
) {
    if !matches!(adapter, "ext_ws" | "ext_ws.bot") || facts.cal_total == 0 {
        return;
    }
    if !capabilities.iter().any(|c| c.area == "calendar") {
        capabilities.push(CapState {
            area: "calendar".into(),
            state: "on",
            missing_scopes: Vec::new(),
            suggested_scopes: Vec::new(),
            caps: vec!["cal.read".into()],
            note: None,
        });
    }
    let explicitly_messaging =
        config.get("channel_messaging").and_then(Value::as_bool) == Some(true);
    let has_connector = config.get("connector").is_some_and(|v| !v.is_null());
    if !explicitly_messaging && facts.spaces == 0 && !has_connector {
        capabilities.retain(|c| c.area != "channel" && c.area != "send_as_you");
    }
}

fn build_linked(conn_id: &str, caps: &[CapState], facts: &ConnFacts) -> Vec<LinkedSummary> {
    let mut linked = Vec::new();
    if has_live_area(caps, "channel") || facts.spaces > 0 {
        linked.push(LinkedSummary {
            domain: "im",
            count: facts.spaces,
            active: None,
            errors: None,
            href: format!("#/channels/acc/{conn_id}"),
        });
    }
    if has_live_area(caps, "calendar") || facts.cal_total > 0 {
        linked.push(LinkedSummary {
            domain: "calendar",
            count: facts.cal_total,
            active: Some(facts.cal_enabled),
            errors: (facts.cal_errors > 0).then_some(facts.cal_errors),
            href: "#/calendar".into(),
        });
    }
    if has_live_area(caps, "repo") || facts.repo_total > 0 {
        linked.push(LinkedSummary {
            domain: "repo",
            count: facts.repo_total,
            active: Some(facts.repo_enabled),
            errors: None,
            href: "#/settings/connections/github".into(),
        });
    }
    if has_live_area(caps, "mail") || facts.mail_folders > 0 {
        linked.push(LinkedSummary {
            domain: "mail",
            count: facts.mail_folders,
            active: (facts.mail_unread > 0).then_some(facts.mail_unread),
            errors: None,
            href: "#/mail".into(),
        });
    }
    if has_live_area(caps, "directory") || facts.teams > 0 {
        linked.push(LinkedSummary {
            domain: "directory",
            count: facts.teams,
            active: None,
            errors: None,
            href: "#/orgs".into(),
        });
    }
    linked
}

impl Connections {
    /// `GET /connections/integrations`: the providers with their adapters, and the caller's
    /// connections with the state of every area and real linked summaries per capability domain.
    pub fn integrations(&self, who: &Caller) -> VaultResult<IntegrationsOut> {
        let started = Instant::now();
        let res = self.build_integrations(who);
        let result_label = if res.is_ok() { "ok" } else { "error" };
        metrics::counter!(
            "steve_connections_integrations_queries_total",
            "result" => result_label
        )
        .increment(1);
        metrics::histogram!("steve_connections_integrations_duration_seconds")
            .record(started.elapsed().as_secs_f64());
        res
    }

    fn collect_facts(
        &self,
        who: &Caller,
        rows: &[(ConnRow, Account)],
    ) -> VaultResult<HashMap<String, ConnFacts>> {
        if rows.is_empty() {
            return Ok(HashMap::new());
        }
        let ws = who.ws.clone();
        let me = who.me.clone();
        let items: Vec<(String, String)> = rows
            .iter()
            .map(|(r, a)| (r.id.clone(), a.party_id.clone()))
            .collect();
        let map = self
            .modules()
            .store
            .read::<_, steve_store::StoreError>(|c| {
                let conn_ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
                let mut party_ids: Vec<&str> = items
                    .iter()
                    .map(|(_, pid)| pid.as_str())
                    .filter(|pid| !pid.is_empty())
                    .collect();
                party_ids.sort_unstable();
                party_ids.dedup();

                let parties = steve_store::parties::names_and_users(c, &party_ids)?;
                let tenants_by_conn =
                    steve_store::connections::v2::tenant_facts_for_connections(c, &ws, &conn_ids)?;
                let spaces_by_conn =
                    steve_store::channel_spaces::active_counts_for_connections(c, &ws, &conn_ids)?;
                let cals_by_conn = steve_store::calendar::CalendarRepo::new(c)
                    .counts_for_connections(&ws, &me, &conn_ids)?;
                let repos_by_conn = steve_store::github::repo_counts_for_connections(c, &conn_ids)?;
                let folders_by_conn =
                    steve_store::mail::folder_counts_for_connections(c, &conn_ids)?;
                let unread_by_conn =
                    steve_store::mail::unread_counts_for_connections(c, &conn_ids)?;
                let teams_by_conn =
                    steve_store::Teams(c).chart_counts_for_connections(&ws, &conn_ids)?;

                let mut out = HashMap::with_capacity(items.len());
                for (conn_id, party_id) in &items {
                    let owner = parties.get(party_id.as_str()).and_then(|(name, user_id)| {
                        (!name.is_empty()).then(|| OwnerRef {
                            party_id: party_id.clone(),
                            name: name.clone(),
                            is_me: user_id.as_deref() == Some(me.as_str()),
                        })
                    });
                    let cal = cals_by_conn.get(conn_id).copied().unwrap_or_default();
                    let repo = repos_by_conn.get(conn_id).copied().unwrap_or_default();
                    let tenant = tenants_by_conn.get(conn_id);
                    out.insert(
                        conn_id.clone(),
                        ConnFacts {
                            owner,
                            tenant_is_personal: tenant.is_some_and(|t| t.is_personal()),
                            tenant_name: tenant.and_then(|t| t.name.clone()),
                            spaces: spaces_by_conn.get(conn_id).copied().unwrap_or(0),
                            cal_total: cal.total,
                            cal_enabled: cal.enabled,
                            cal_errors: cal.errors,
                            repo_total: repo.total,
                            repo_enabled: repo.enabled,
                            mail_folders: folders_by_conn.get(conn_id).copied().unwrap_or(0),
                            mail_unread: unread_by_conn.get(conn_id).copied().unwrap_or(0),
                            teams: teams_by_conn.get(conn_id).copied().unwrap_or(0),
                        },
                    );
                }
                Ok(out)
            })?;
        Ok(map)
    }

    fn build_integrations(&self, who: &Caller) -> VaultResult<IntegrationsOut> {
        let rows = self.visible(who)?;
        let facts_map = self.collect_facts(who, &rows)?;
        let mut providers: Vec<ProviderOut> = Vec::new();
        let slot = |providers: &mut Vec<ProviderOut>, id: &str, name: &str| -> usize {
            if let Some(i) = providers.iter().position(|p| p.id == id) {
                return i;
            }
            providers.push(ProviderOut {
                id: id.into(),
                name: name.into(),
                status: "supported",
                adapters: Vec::new(),
                areas: Vec::new(),
                connections: Vec::new(),
            });
            providers.len() - 1
        };
        // the providers an adapter presents, for the connections that name theirs
        let mut known: Vec<(String, String)> = Vec::new();
        for p in self.providers() {
            let i = p.integration();
            if !known.iter().any(|(id, _)| *id == i.provider) {
                known.push((i.provider.clone(), i.provider_name.clone()));
            }
            let k = slot(&mut providers, &i.provider, &i.provider_name);
            providers[k].adapters.push(AdapterInfo {
                id: p.id().into(),
                name: p.display_name(),
                identity: i.identity.clone(),
                auth: p.auth(),
                device: p.oauth().is_some_and(|s| s.device_url.is_some()),
                fields: fields_shown(p.as_ref()),
                capabilities: i.capabilities,
                pairing: p.pairing(),
                channel: self.channel_summary(p.id()).cloned(),
            });
        }
        let mut grouped = Vec::new();
        let default_facts = ConnFacts::default();
        for (r, a) in &rows {
            let facts = facts_map.get(&r.id).unwrap_or(&default_facts);
            let Some(p) = self.provider(&r.adapter) else {
                // its adapter is not installed: listed under the provider of its system when
                // there is one, so it can be seen and disconnected
                let k = slot(&mut providers, &a.system_id, &a.system_id);
                let info = uninstalled(r, a, &providers[k].id, &providers[k].name, facts);
                grouped.push((
                    r.id.clone(),
                    providers[k].id.clone(),
                    providers[k].name.clone(),
                    info.clone(),
                ));
                providers[k].connections.push(info);
                continue;
            };
            let mut i = p.integration_for(&r.config);
            listed_under(&mut i, &r.config, &known);
            let k = slot(&mut providers, &i.provider, &i.provider_name);
            let info = self.info(p.as_ref(), &i, r, a, facts);
            let key = installation_key(&r.id, &r.config);
            // an installation whose holder isn't visible (or is gone) stands on its own
            let key = if rows.iter().any(|(x, _)| x.id == key) {
                key
            } else {
                r.id.clone()
            };
            grouped.push((
                key,
                i.provider.clone(),
                i.provider_name.clone(),
                info.clone(),
            ));
            providers[k].connections.push(info);
        }
        populate_provider_areas(&mut providers);
        let rank = |id: &str| ORDER.iter().position(|o| *o == id).unwrap_or(ORDER.len());
        providers.sort_by_key(|p| rank(&p.id));
        let mut installations = installations(grouped);
        installations.sort_by_key(|x| rank(&x.provider));
        Ok(IntegrationsOut {
            installations,
            areas: AREAS
                .iter()
                .map(|(id, _)| AreaOut {
                    id,
                    label: area_label(id),
                })
                .collect(),
            domains: DOMAINS
                .iter()
                .map(|(id, areas)| DomainOut {
                    id,
                    label: domain_label(id),
                    areas: areas.to_vec(),
                })
                .collect(),
            providers,
            callback_urls: self.callback_urls(),
        })
    }

    fn info(
        &self,
        p: &dyn ConnectionProvider,
        i: &Integration,
        r: &ConnRow,
        a: &Account,
        facts: &ConnFacts,
    ) -> ConnectionInfo {
        let (caps, available) = self.effective_caps_and_available(r);
        super::service::record_caps_convergence("read", &r.caps, &caps);
        let mut capabilities = p.connection_capabilities(i, &caps, &available, &r.config);
        reconcile_ext_ws_capabilities(&r.adapter, &r.config, facts, &mut capabilities);
        let detail = p.integration_detail(&r.config, &capabilities);
        let linked = build_linked(&r.id, &capabilities, facts);
        ConnectionInfo {
            id: r.id.clone(),
            account_id: r.account_id.clone(),
            adapter: r.adapter.clone(),
            adapter_name: p.display_name(),
            provider: i.provider.clone(),
            provider_name: i.provider_name.clone(),
            plugin_id: plugin_id_of(&r.config),
            identity: i.identity.clone(),
            name: if a.display_name.is_empty() {
                a.handle_display.clone()
            } else {
                a.display_name.clone()
            },
            handle: if a.handle_display.is_empty() {
                a.handle.clone()
            } else {
                a.handle_display.clone()
            },
            status: r.status.clone(),
            health: HealthOut {
                last_ok: r.health.last_ok,
                last_error: r.health.last_error.clone(),
                error_at: r.health.error_at,
            },
            last_sync: r.last_sync,
            caps,
            available_caps: available,
            capabilities,
            owner: facts.owner.clone(),
            tenant_name: resolve_tenant_name(facts, p.integration_tenant(&r.config), &r.config),
            linked,
            warning: r
                .config
                .get("warning")
                .and_then(Value::as_str)
                .map(String::from),
            detail,
            installed: true,
        }
    }
}

/// A connection whose adapter is not installed, as the page lists it: its name, handle, status
/// and health; no areas, no provider facts.
fn uninstalled(
    r: &ConnRow,
    a: &Account,
    provider: &str,
    provider_name: &str,
    facts: &ConnFacts,
) -> ConnectionInfo {
    let linked = build_linked(&r.id, &[], facts);
    ConnectionInfo {
        id: r.id.clone(),
        account_id: r.account_id.clone(),
        adapter: r.adapter.clone(),
        adapter_name: r.adapter.clone(),
        provider: provider.into(),
        provider_name: provider_name.into(),
        plugin_id: plugin_id_of(&r.config),
        identity: String::new(),
        name: if a.display_name.is_empty() {
            a.handle_display.clone()
        } else {
            a.display_name.clone()
        },
        handle: if a.handle_display.is_empty() {
            a.handle.clone()
        } else {
            a.handle_display.clone()
        },
        status: r.status.clone(),
        health: HealthOut {
            last_ok: r.health.last_ok,
            last_error: r.health.last_error.clone(),
            error_at: r.health.error_at,
        },
        last_sync: r.last_sync,
        caps: Vec::new(),
        available_caps: Vec::new(),
        capabilities: Vec::new(),
        owner: facts.owner.clone(),
        tenant_name: resolve_tenant_name(facts, None, &r.config),
        linked,
        warning: None,
        detail: None,
        installed: false,
    }
}

fn populate_provider_areas(providers: &mut [ProviderOut]) {
    for p in providers {
        let mut areas: Vec<ProviderArea> = Vec::new();
        let mut add = |area: &str, supported: bool| match areas.iter_mut().find(|a| a.area == area)
        {
            Some(a) if supported => a.state = "supported",
            Some(_) => {}
            None => areas.push(ProviderArea {
                area: area.into(),
                state: if supported { "supported" } else { "planned" },
            }),
        };
        for a in &p.adapters {
            for c in &a.capabilities {
                add(&c.area, !c.planned);
            }
        }
        let rank = |id: &str| {
            AREAS
                .iter()
                .position(|(a, _)| *a == id)
                .unwrap_or(AREAS.len())
        };
        areas.sort_by_key(|a| rank(&a.area));
        p.areas = areas;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn s(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|x| x.to_string()).collect()
    }

    fn channel() -> CapSpec {
        CapSpec::supported("channel", &["msg.receive", "msg.send"]).with_scopes(vec![
            ScopeSpec::new("im:message", "发消息", true),
            ScopeSpec::new("im:message.group_msg", "收群里所有消息", false),
        ])
    }

    #[test]
    fn derives_areas_from_caps() {
        let i = Integration::from_caps(
            "mail",
            "邮箱",
            &["mail.read", "mail.send", "events", "cal.read"],
        );
        let areas: Vec<_> = i.capabilities.iter().map(|c| c.area.as_str()).collect();
        assert_eq!(areas, ["mail", "calendar"]);
        assert_eq!(i.capabilities[0].caps, s(&["mail.read", "mail.send"]));
        assert!(i.capabilities.iter().all(|c| !c.planned));
    }

    #[test]
    fn on_off_and_missing() {
        let all = s(&["msg.receive", "msg.send"]);
        let ok = json!({"permissions": [{"scope": "im:message", "status": "granted"}]});
        let st = cap_state(&channel(), &all, &all, &ok);
        assert_eq!((st.state, st.caps.len()), ("on", 2));

        // a required scope reported 未开通
        let miss = json!({"permissions": [
            {"scope": "im:message", "status": "missing"},
            {"scope": "im:message.group_msg", "status": "missing"},
        ]});
        let st = cap_state(&channel(), &all, &all, &miss);
        assert_eq!(st.state, "missing");
        assert_eq!(st.missing_scopes, s(&["im:message"]));
        assert_eq!(st.suggested_scopes, s(&["im:message.group_msg"]));

        // only the suggested one missing: still on, with the hint
        let sug = json!({"permissions": [{"scope": "im:message.group_msg", "status": "missing"}]});
        let st = cap_state(&channel(), &all, &all, &sug);
        assert_eq!(st.state, "on");
        assert_eq!(st.suggested_scopes, s(&["im:message.group_msg"]));

        // switched off by you
        assert_eq!(cap_state(&channel(), &[], &all, &ok).state, "off");
    }

    #[test]
    fn grant_without_the_caps_is_missing() {
        let st = cap_state(&channel(), &[], &[], &Value::Null);
        assert_eq!(st.state, "missing");
        assert_eq!(st.missing_scopes, s(&["im:message"]));
        let granted = json!({"permissions": [{"scope": "im:message", "status": "granted"}]});
        assert!(
            cap_state(&channel(), &[], &[], &granted)
                .missing_scopes
                .is_empty()
        );
    }

    #[test]
    fn planned_never_live() {
        let spec = CapSpec::planned("calendar", "读日程");
        let all = s(&["cal.read"]);
        let st = cap_state(&spec, &all, &all, &Value::Null);
        assert_eq!(st.state, "planned");
        assert!(st.caps.is_empty());
        assert_eq!(st.note.as_deref(), Some("读日程"));
    }
}

#[cfg(test)]
mod platform_tests {
    use super::*;
    use serde_json::json;

    fn generic() -> Integration {
        Integration {
            provider: "ext_ws".into(),
            provider_name: "其他聊天工具".into(),
            identity: "self".into(),
            capabilities: Vec::new(),
        }
    }

    #[test]
    fn a_connection_naming_a_known_platform_is_listed_under_it() {
        let known = vec![
            ("feishu".to_string(), "飞书 / Lark".to_string()),
            ("ext_ws".into(), "其他聊天工具".into()),
        ];
        let mut i = generic();
        listed_under(&mut i, &json!({"platform": "feishu"}), &known);
        assert_eq!(
            (
                i.provider.as_str(),
                i.provider_name.as_str(),
                i.identity.as_str()
            ),
            ("feishu", "飞书 / Lark", "self")
        );
        // unknown, absent or not a string: where its adapter is
        for config in [
            json!({"platform": "slack"}),
            json!({}),
            json!({"platform": 3}),
            Value::Null,
        ] {
            let mut i = generic();
            listed_under(&mut i, &config, &known);
            assert_eq!(i.provider, "ext_ws", "{config}");
        }
    }

    #[test]
    fn domain_mapping_and_legacy_calendar_reconcile() {
        assert_eq!(domain_of_area("channel"), Some("im"));
        assert_eq!(domain_of_area("send_as_you"), Some("im"));
        assert_eq!(domain_of_area("calendar"), Some("calendar"));
        assert_eq!(domain_of_area("docs"), Some("docs"));
        assert_eq!(domain_of_area("sheets"), Some("docs"));
        assert_eq!(domain_of_area("directory"), Some("directory"));
        assert_eq!(domain_of_area("mail"), Some("mail"));
        assert_eq!(domain_of_area("repo"), Some("repo"));
        assert_eq!(domain_of_area("tasks"), Some("tasks"));
        assert_eq!(domain_of_area("approval"), Some("tasks"));
        assert_eq!(domain_of_area("minutes"), Some("tasks"));
        assert_eq!(domain_of_area("unknown_area"), None);

        // Legacy ext_ws calendar connector (no connector field in config yet, 19 calendars, 0 spaces)
        let mut caps = vec![
            CapState {
                area: "channel".into(),
                state: "on",
                missing_scopes: vec![],
                suggested_scopes: vec![],
                caps: vec!["msg.receive".into()],
                note: None,
            },
            CapState {
                area: "send_as_you".into(),
                state: "off",
                missing_scopes: vec![],
                suggested_scopes: vec![],
                caps: vec![],
                note: None,
            },
        ];
        let facts = ConnFacts {
            cal_total: 19,
            cal_enabled: 6,
            cal_errors: 1,
            ..Default::default()
        };
        reconcile_ext_ws_capabilities(
            "ext_ws",
            &json!({"plugin_id": "openlark-connector"}),
            &facts,
            &mut caps,
        );
        let areas: Vec<&str> = caps.iter().map(|c| c.area.as_str()).collect();
        assert_eq!(areas, ["calendar"]);

        let linked = build_linked("con_43a8", &caps, &facts);
        assert_eq!(linked.len(), 1);
        assert_eq!(linked[0].domain, "calendar");
        assert_eq!(linked[0].count, 19);
        assert_eq!(linked[0].active, Some(6));
        assert_eq!(linked[0].errors, Some(1));
        assert_eq!(linked[0].href, "#/calendar");
    }
}
