//! Accounts and identification (slice A1): systems, accounts
//! (some party's identity in some system), their handles, the `email_prefix` match rule, and
//! [`identify::identify`], which turns a handle seen on a channel, in mail or in a directory into an
//! account and a contact.
//!
//! Accounts never hold secrets: passwords, tokens and full card numbers live in the vault (V1/V2); an
//! account row of a bank card keeps only its last four digits.
//!
//! - [`repo`] — the SQL (tables of migration 5, owned by steve-store);
//! - [`service`] — the rules, shared by REST, the change operations and identification;
//! - [`identify`] — identification of a handle as a contact;
//! - [`claim`] — your own identity claimed into “我” when you connect it;
//! - [`ops`] — `account.add` / `account.patch` change operations;
//! - [`api`] — the REST handlers; [`routes`] is what the integrator mounts under `/api`.
//!
//! Integration (integrator):
//! 1. `.merge(steve_modules::accounts::routes(conns.clone()))` on the `/api` router, behind the `Caller` layer;
//! 2. `steve_modules::accounts::register(&mut registry)` (change operations);
//! 3. `steve_modules::accounts::plug(&mut ports)` before building the contacts router ([`Ports`]:
//!    `PartyHooks` + `HandleSearch`), so contact lists count accounts, `q` matches handles, and
//!    deleting/merging/splitting a contact takes its accounts along in the same transaction.

pub mod api;
pub mod claim;
pub mod connections;
pub mod enrich;
pub mod identify;
pub mod ops;
pub mod repo;
pub mod service;

use std::sync::Arc;

use serde_json::{Value, json};

use crate::contacts::{HandleSearch, PartyHooks, Ports};
use crate::{ApiError, ApiResult, Registry};

pub use api::routes;
pub use enrich::{
    AvatarAsset, CHANNEL_TENANT_SYSTEM, Enriched, Enrichment, TenantHint, enrich, ext_ws_realm,
    is_opaque_handle, looks_like_handle, matches_raw_handle, tenant_org, tenant_org_in_system,
};
pub use identify::{AnyHandle, ExtraHandle, Hints, Identified, identify, identify_any};

/// Registers the module's change operations.
pub fn register(reg: &mut Registry) {
    reg.op("account.add", Box::new(ops::AccountAdd))
        .op("account.patch", Box::new(ops::AccountPatchOp));
}

/// What the accounts module plugs into contacts, alone.
pub fn ports() -> Ports {
    let mut p = Ports::default();
    plug(&mut p);
    p
}

/// Adds the accounts module to the contacts ports other modules fill too.
pub fn plug(p: &mut Ports) {
    p.hooks.push(Arc::new(AccountHooks));
    p.handles = Some(Arc::new(AccountHandles));
}

/// [`PartyHooks`] of the accounts module. Its merge result is kept under `moved.hooks.vault`:
/// `{"accounts": [<moved account ids>]}`.
pub struct AccountHooks;

impl PartyHooks for AccountHooks {
    fn name(&self) -> &str {
        "vault"
    }

    /// Deletes the party's accounts and their handles; linked vault items stay, unlinked. An account
    /// with a connection refuses (“我” and the own organization cannot be deleted anyway).
    fn on_delete(&self, w: &mut steve_store::W<'_>, ws: &str, party_id: &str) -> ApiResult<()> {
        let accounts = steve_store::Accounts(w).of_party(ws, party_id)?;
        for a in &accounts {
            if steve_store::Connections(w).brief(&a.id)?.is_some() {
                return Err(ApiError::conflict(steve_i18n::t!(
                    "modules.accounts.disconnect_first"
                )));
            }
        }
        for a in &accounts {
            steve_store::Accounts(w).delete(&a.id)?;
            w.emit(service::account_event(ws, &a.id));
            w.emit(service::account_config_event(ws, &a.id));
        }
        Ok(())
    }

    /// Moves `from`'s accounts to `into`.
    fn on_merge(
        &self,
        w: &mut steve_store::W<'_>,
        ws: &str,
        from: &str,
        into: &str,
        origin: crate::contacts::MergeOrigin,
    ) -> ApiResult<Value> {
        let mut accounts = steve_store::Accounts(w);
        let ids: Vec<_> = accounts
            .of_party(ws, from)?
            .into_iter()
            .map(|a| a.id)
            .collect();
        let moved = accounts.move_party(ws, &ids, from, into)?;
        for id in &moved {
            w.emit(service::account_event(ws, id));
            if origin == crate::contacts::MergeOrigin::Confirmed {
                w.emit(service::account_config_event(ws, id));
            }
        }
        Ok(json!({ "accounts": moved }))
    }

    /// Moves the accounts recorded by [`AccountHooks::on_merge`] back to `from`, if they are still on
    /// `into` (one moved by hand since stays where you put it).
    fn on_split(
        &self,
        w: &mut steve_store::W<'_>,
        ws: &str,
        from: &str,
        into: &str,
        moved: &Value,
    ) -> ApiResult<()> {
        let ids: Vec<String> = moved
            .get("accounts")
            .and_then(Value::as_array)
            .map(|xs| {
                xs.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        for id in steve_store::Accounts(w).move_party(ws, &ids, into, from)? {
            w.emit(service::account_event(ws, &id));
            w.emit(service::account_config_event(ws, &id));
        }
        Ok(())
    }
}

/// [`HandleSearch`] over `account_handles` and the display handles.
pub struct AccountHandles;

impl HandleSearch for AccountHandles {
    fn parties(&self, c: &mut steve_store::R<'_>, ws: &str, q: &str) -> ApiResult<Vec<String>> {
        Ok(steve_store::Accounts(c).parties_by_handle(ws, q)?)
    }

    fn count(&self, c: &mut steve_store::R<'_>, ws: &str, party_id: &str) -> ApiResult<i64> {
        Ok(steve_store::Accounts(c).count_of(ws, party_id)?)
    }
}
