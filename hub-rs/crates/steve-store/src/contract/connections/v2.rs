//! Strongly-typed `channel.v2` connection state on `connections`: locked [`AccountMode`],
//! plugin-reported [`TenantKind`] / `tenant_name`, enterprise `org_party_id` binding, and
//! persisted runtime [`ChannelCapabilities`] snapshots.

use std::collections::HashMap;

use sea_query::{Expr, ExprTrait, Func, JoinType, Order, Query};
use steve_channel_api::{AccountMode, ChannelCapabilities, TenantInfo, TenantKind};

use crate::contract::Q;
use crate::{Read, Result, W};

/// Maps [`AccountMode`] to its checked SQL column value.
pub const fn account_mode_str(mode: AccountMode) -> &'static str {
    match mode {
        AccountMode::Bot => "bot",
        AccountMode::DelegatedUser => "delegated_user",
    }
}

/// Parses a checked SQL `account_mode` value back into [`AccountMode`].
pub fn parse_account_mode(raw: &str) -> Option<AccountMode> {
    match raw {
        "bot" => Some(AccountMode::Bot),
        "delegated_user" => Some(AccountMode::DelegatedUser),
        _ => None,
    }
}

/// Maps [`TenantKind`] to its checked SQL column value.
pub const fn tenant_kind_str(kind: TenantKind) -> &'static str {
    match kind {
        TenantKind::Enterprise => "enterprise",
        TenantKind::Personal => "personal",
        TenantKind::Community => "community",
        TenantKind::Unknown => "unknown",
    }
}

/// Parses a checked SQL `tenant_kind` value back into [`TenantKind`].
pub fn parse_tenant_kind(raw: &str) -> Option<TenantKind> {
    match raw {
        "enterprise" => Some(TenantKind::Enterprise),
        "personal" => Some(TenantKind::Personal),
        "community" => Some(TenantKind::Community),
        "unknown" => Some(TenantKind::Unknown),
        _ => None,
    }
}

/// Hydrated `channel.v2` state stored on a `connections` row.
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectionV2State {
    pub account_mode: Option<AccountMode>,
    pub tenant_kind: Option<TenantKind>,
    pub tenant_name: Option<String>,
    pub org_party_id: Option<String>,
    pub capabilities: Option<ChannelCapabilities>,
    pub capabilities_updated_at: Option<i64>,
}

/// Outcome of persisting `channel.v2` handshake metadata onto a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveConnectionV2Outcome {
    Saved,
    NotFound,
    /// The connection already locked a different [`AccountMode`] (`bot` vs `delegated_user`),
    /// which MUST NOT silently flip across reconnects (`account_changed` fail-closed rule).
    AccountModeConflict {
        locked: AccountMode,
        attempted: AccountMode,
    },
    /// Only [`TenantKind::Enterprise`] connections may bind an organization party (`org_party_id`).
    /// Personal, Community, and Unknown accounts MUST NEVER fabricate or link an employer org.
    NonEnterpriseCannotBindOrg {
        kind: TenantKind,
    },
}

/// Connection statuses considered active when deriving a space's enterprise organization party
/// (aligned with `Connections::live`: transient transport `error` remains attached, whereas
/// `paused`, `reauth`, and `revoked` connections are excluded).
const ACTIVE_ENTERPRISE_CONNECTION_STATUSES: [&str; 2] = ["ok", "error"];

/// Returns distinct non-empty `connections.org_party_id` values joined from active
/// (`left_at IS NULL`) `space_identities` rows for `space_id` in `ws` whose connection is active
/// (`ok` or `error`) and marked [`TenantKind::Enterprise`].
pub fn active_space_enterprise_org_parties(
    r: &mut impl Read,
    ws: &str,
    space_id: &str,
) -> Result<Vec<String>> {
    r.all(
        Query::select()
            .distinct()
            .column(("c", "org_party_id"))
            .from_as("space_identities", "si")
            .join_as(
                JoinType::InnerJoin,
                "connections",
                "c",
                Expr::col(("c", "id")).equals(("si", "connection_id")),
            )
            .and_where(Expr::col(("si", "workspace_id")).eq(ws))
            .and_where(Expr::col(("si", "space_id")).eq(space_id))
            .and_where(Expr::col(("si", "left_at")).is_null())
            .and_where(Expr::col(("c", "workspace_id")).eq(ws))
            .and_where(Expr::col(("c", "status")).is_in(ACTIVE_ENTERPRISE_CONNECTION_STATUSES))
            .and_where(Expr::col(("c", "tenant_kind")).eq(tenant_kind_str(TenantKind::Enterprise)))
            .and_where(Expr::col(("c", "org_party_id")).is_not_null())
            .and_where(Expr::from(Func::cust("trim").arg(Expr::col(("c", "org_party_id")))).ne(""))
            .order_by(("c", "org_party_id"), Order::Asc),
        |row| row.get(0),
    )
}

/// Loads `channel.v2` state (`account_mode`, `tenant_kind`, `tenant_name`, `org_party_id`,
/// `capabilities`) for a connection.
pub fn load_state(r: &mut impl Read, ws: &str, conn_id: &str) -> Result<Option<ConnectionV2State>> {
    r.one(
        Query::select()
            .columns([
                "account_mode",
                "tenant_kind",
                "tenant_name",
                "org_party_id",
                "capabilities_json",
                "capabilities_updated_at",
            ])
            .from("connections")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(conn_id)),
        |row| {
            let mode_raw: Option<String> = row.get(0)?;
            let kind_raw: Option<String> = row.get(1)?;
            let tenant_name: Option<String> = row.get(2)?;
            let org_party_id: Option<String> = row.get(3)?;
            let caps_raw: Option<String> = row.get(4)?;
            let updated_at: Option<i64> = row.get(5)?;
            let capabilities = caps_raw
                .as_deref()
                .and_then(|s| serde_json::from_str::<ChannelCapabilities>(s).ok());
            Ok(ConnectionV2State {
                account_mode: mode_raw.as_deref().and_then(parse_account_mode),
                tenant_kind: kind_raw.as_deref().and_then(parse_tenant_kind),
                tenant_name,
                org_party_id,
                capabilities,
                capabilities_updated_at: updated_at,
            })
        },
    )
}

/// Persists `account_mode`, `tenant_kind`, `tenant_name`, `org_party_id`, and `capabilities_json`
/// after a successful `channel.v2` `hello` handshake.
///
/// Enforces two fail-closed invariants:
/// 1. Locked `account_mode`: once recorded, a handshake reporting a different mode returns
///    [`SaveConnectionV2Outcome::AccountModeConflict`] without mutating the row.
/// 2. Org boundary: only [`TenantKind::Enterprise`] connections may bind `org_party_id`; any
///    non-enterprise account attempting to bind an org returns
///    [`SaveConnectionV2Outcome::NonEnterpriseCannotBindOrg`].
#[allow(clippy::too_many_arguments)]
pub fn save_state(
    w: &mut W<'_>,
    ws: &str,
    conn_id: &str,
    mode: AccountMode,
    tenant: &TenantInfo,
    org_party_id: Option<&str>,
    capabilities: &ChannelCapabilities,
    updated_at: i64,
) -> Result<SaveConnectionV2Outcome> {
    if tenant.kind != TenantKind::Enterprise && org_party_id.is_some() {
        return Ok(SaveConnectionV2Outcome::NonEnterpriseCannotBindOrg { kind: tenant.kind });
    }
    let existing: Option<Option<String>> = w.one(
        Query::select()
            .column("account_mode")
            .from("connections")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(conn_id)),
        |row| row.get(0),
    )?;
    let Some(existing_mode_raw) = existing else {
        return Ok(SaveConnectionV2Outcome::NotFound);
    };
    if let Some(locked) = existing_mode_raw.as_deref().and_then(parse_account_mode)
        && locked != mode
    {
        return Ok(SaveConnectionV2Outcome::AccountModeConflict {
            locked,
            attempted: mode,
        });
    }

    let safe_tenant_name = if tenant.kind == TenantKind::Personal {
        None
    } else {
        tenant.name.as_deref()
    };
    let caps_json = serde_json::to_string(capabilities)?;
    let changed = w.exec(
        Query::update()
            .table("connections")
            .value("account_mode", account_mode_str(mode))
            .value("tenant_kind", tenant_kind_str(tenant.kind))
            .value("tenant_name", safe_tenant_name)
            .value("org_party_id", org_party_id)
            .value("capabilities_json", caps_json)
            .value("capabilities_updated_at", updated_at)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(conn_id)),
    )?;
    if changed == 0 {
        return Ok(SaveConnectionV2Outcome::NotFound);
    }
    Ok(SaveConnectionV2Outcome::Saved)
}

/// Binds or clears `org_party_id` on an existing `channel.v2` connection.
///
/// Rejects binding a non-`None` `org_party_id` unless the connection's persisted `tenant_kind` is
/// [`TenantKind::Enterprise`].
pub fn set_org_party_id(
    w: &mut W<'_>,
    ws: &str,
    conn_id: &str,
    org_party_id: Option<&str>,
) -> Result<SaveConnectionV2Outcome> {
    let existing: Option<Option<String>> = w.one(
        Query::select()
            .column("tenant_kind")
            .from("connections")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(conn_id)),
        |row| row.get(0),
    )?;
    let Some(kind_raw) = existing else {
        return Ok(SaveConnectionV2Outcome::NotFound);
    };
    let kind = kind_raw
        .as_deref()
        .and_then(parse_tenant_kind)
        .unwrap_or(TenantKind::Unknown);
    if org_party_id.is_some() && kind != TenantKind::Enterprise {
        return Ok(SaveConnectionV2Outcome::NonEnterpriseCannotBindOrg { kind });
    }
    let changed = w.exec(
        Query::update()
            .table("connections")
            .value("org_party_id", org_party_id)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(conn_id)),
    )?;
    if changed == 0 {
        return Ok(SaveConnectionV2Outcome::NotFound);
    }
    Ok(SaveConnectionV2Outcome::Saved)
}

/// Updates only the runtime `capabilities_json` snapshot (e.g. on `CapabilitiesChanged`).
pub fn update_capabilities(
    w: &mut W<'_>,
    ws: &str,
    conn_id: &str,
    capabilities: &ChannelCapabilities,
    updated_at: i64,
) -> Result<bool> {
    let caps_json = serde_json::to_string(capabilities)?;
    let changed = w.exec(
        Query::update()
            .table("connections")
            .value("capabilities_json", caps_json)
            .value("capabilities_updated_at", updated_at)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(conn_id)),
    )?;
    Ok(changed > 0)
}

/// Cleans up orphaned `channel_tenant` accounts/handles and `org_domains` on `org_party_id` once
/// the last workspace connection bound to that enterprise tenant is permanently disconnected.
pub fn cleanup_orphaned_tenant_org(w: &mut W<'_>, ws: &str, org_party_id: &str) -> Result<bool> {
    let still_bound: i64 = w
        .one(
            Query::select()
                .expr(Expr::col("id").count())
                .from("connections")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("org_party_id").eq(org_party_id)),
            |row| row.get(0),
        )?
        .unwrap_or(0);
    if still_bound > 0 {
        return Ok(false);
    }
    let tenant_accounts: Vec<String> = w.all(
        Query::select()
            .column("id")
            .from("accounts")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("party_id").eq(org_party_id))
            .and_where(Expr::col("system_id").eq("channel_tenant")),
        |row| row.get(0),
    )?;
    for account_id in tenant_accounts {
        crate::contract::account_rows::Accounts(w).delete(&account_id)?;
    }
    w.exec(
        Query::delete()
            .from_table("org_domains")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("org_id").eq(org_party_id)),
    )?;
    Ok(true)
}

/// Structured `channel.v2` tenant fields projected for a connection overview row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConnectionTenantFact {
    pub kind: Option<TenantKind>,
    pub name: Option<String>,
}

impl ConnectionTenantFact {
    /// True when the `channel.v2` handshake explicitly marked this connection as personal.
    pub fn is_personal(&self) -> bool {
        self.kind == Some(TenantKind::Personal)
    }
}

/// Batch-loads persisted `tenant_kind` and `tenant_name` for `conn_ids` in `ws`.
/// Enforces fail-closed suppression of `name` when `tenant_kind = 'personal'`.
pub fn tenant_facts_for_connections(
    r: &mut impl Read,
    ws: &str,
    conn_ids: &[&str],
) -> Result<HashMap<String, ConnectionTenantFact>> {
    if conn_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let ids = r.db().dialect().text_array(conn_ids)?;
    let rows = r.all(
        Query::select()
            .columns(["id", "tenant_kind", "tenant_name"])
            .from("connections")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").in_subquery(ids)),
        |row| {
            let id: String = row.get(0)?;
            let kind_raw: Option<String> = row.get(1)?;
            let name_raw: Option<String> = row.get(2)?;
            let kind = kind_raw.as_deref().and_then(parse_tenant_kind);
            let name = if kind == Some(TenantKind::Personal) {
                None
            } else {
                name_raw
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            };
            Ok((id, ConnectionTenantFact { kind, name }))
        },
    )?;
    Ok(rows.into_iter().collect())
}
